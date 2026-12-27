//! Updates from GitHub releases: a daily check, and installing one from the web UI.
//!
//! Installing replaces only the program file, which works where the service can write it (the
//! user install). The system install is read-only to the service, so there it only shows the news.

use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        LazyLock, Mutex,
    },
    time::{Duration, Instant},
};

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use tracing::{info, warn};

use crate::{calls, run, run_for};

const REPO: &str = "vodaben/bluetooth-audio-mixer";
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(300);

/// Files deploy-ubuntu.sh installs beside the program, under ~/.config.
const SETTINGS: [(&str, &str); 3] = [
    ("systemd/user/bluetooth-audio-mixer.service", include_str!("../deploy/bluetooth-audio-mixer.user.service")),
    ("pipewire/pipewire.conf.d/10-lowlatency.conf", include_str!("../deploy/user-config/10-lowlatency.conf")),
    ("wireplumber/wireplumber.conf.d/51-bt-mixer.conf", include_str!("../deploy/user-config/51-bt-mixer.conf")),
];

struct Found {
    /// Newest release, e.g. "v1.0.4". Always passes `version`.
    latest: Option<String>,
    checked: Option<Instant>,
    error: Option<String>,
}
static FOUND: Mutex<Found> = Mutex::new(Found { latest: None, checked: None, error: None });
static INSTALLING: AtomicBool = AtomicBool::new(false);

/// "v1.2.3" as numbers. Strict, because the tag ends up in URLs and file names.
fn version(tag: &str) -> Option<[u64; 3]> {
    let parts: Vec<u64> = tag
        .strip_prefix('v')?
        .split('.')
        .map(|p| p.bytes().all(|b| b.is_ascii_digit()).then(|| p.parse().ok())?)
        .collect::<Option<_>>()?;
    parts.try_into().ok()
}

fn is_newer(tag: &str, current: &str) -> bool {
    version(tag) > version(&format!("v{current}"))
}

fn arch() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Some("amd64"),
        "aarch64" => Some("arm64"),
        _ => None,
    }
}

/// The program file, if the service can replace it and systemd will start it again.
static EXE: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    use std::os::unix::ffi::OsStrExt;
    std::env::var_os("INVOCATION_ID")?; // set by systemd
    arch()?;
    let exe = std::env::current_exe().ok().filter(|e| e.exists())?;
    let dir = std::ffi::CString::new(exe.parent()?.as_os_str().as_bytes()).ok()?;
    // SAFETY: `dir` is a valid C string.
    (unsafe { libc::access(dir.as_ptr(), libc::W_OK) } == 0).then_some(exe)
});

/// Installed settings files that differ from this version's. User install only.
static OUTDATED: LazyLock<Vec<&str>> = LazyLock::new(|| {
    let Some(home) = std::env::var_os("HOME") else { return Vec::new() };
    outdated(&Path::new(&home).join(".config"))
});

fn outdated(config: &Path) -> Vec<&'static str> {
    if !config.join(SETTINGS[0].0).exists() {
        return Vec::new();
    }
    SETTINGS
        .iter()
        .filter(|(file, want)| std::fs::read_to_string(config.join(file)).ok().as_deref() != Some(*want))
        .map(|(file, _)| *file)
        .collect()
}

pub fn status() -> Value {
    let f = FOUND.lock().unwrap();
    json!({
        "current": CURRENT,
        "latest": f.latest,
        "available": f.latest.as_deref().is_some_and(|t| is_newer(t, CURRENT)),
        "url": f.latest.as_ref().map(|t| format!("https://github.com/{REPO}/releases/tag/{t}")),
        "checked_ago": f.checked.map(|t| t.elapsed().as_secs()),
        "error": f.error,
        "can_install": EXE.is_some(),
        "installing": INSTALLING.load(SeqCst),
        "outdated_settings": *OUTDATED,
    })
}

pub fn start() {
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(30)).await; // the network may still be coming up
        loop {
            let hours = match check().await {
                Ok(()) => 24,
                Err(e) => {
                    warn!("checking for updates: {e:#}");
                    1
                }
            };
            tokio::time::sleep(Duration::from_secs(hours * 3600)).await;
        }
    });
}

pub async fn check() -> Result<()> {
    let r = latest().await;
    let mut f = FOUND.lock().unwrap();
    f.checked = Some(Instant::now());
    f.error = r.as_ref().err().map(|e| format!("{e:#}"));
    f.latest = Some(r?);
    Ok(())
}

async fn latest() -> Result<String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let out = run("curl", &["-fsSL", "--proto", "=https", &url]).await?;
    let v: Value = serde_json::from_slice(&out).context("GitHub's answer")?;
    let tag = v["tag_name"].as_str().unwrap_or_default();
    version(tag).ok_or_else(|| anyhow!("unexpected release name {tag:?}"))?;
    Ok(tag.to_string())
}

/// Download, verify and swap in the newest release. The caller restarts the service.
pub async fn install() -> Result<()> {
    if INSTALLING.swap(true, SeqCst) {
        return Err(anyhow!("an update is already being installed"));
    }
    let r = try_install().await;
    // Stays set on success: the restart is on its way.
    if let Err(e) = &r {
        warn!("update not installed: {e:#}");
        INSTALLING.store(false, SeqCst);
    }
    r
}

fn not_in_call() -> Result<()> {
    if calls::in_call() { Err(anyhow!("a call is going through the car; update when it ends")) } else { Ok(()) }
}

async fn try_install() -> Result<()> {
    let exe = EXE.as_deref().ok_or_else(|| anyhow!("this install can't update itself; use the deploy script"))?;
    let arch = arch().ok_or_else(|| anyhow!("no release for this machine"))?;
    let tag = FOUND.lock().unwrap().latest.clone().filter(|t| is_newer(t, CURRENT));
    let tag = tag.ok_or_else(|| anyhow!("no newer release found"))?;
    not_in_call()?;

    // Beside the program: same disk, so the swap is one rename, and no other user can write there.
    let dir = exe.with_file_name(".bluetooth-audio-mixer.update");
    std::fs::remove_dir_all(&dir).ok(); // left by an interrupted update
    std::fs::create_dir(&dir).with_context(|| format!("creating {dir:?}"))?;
    let r = async {
        let name = format!("bluetooth-audio-mixer-{tag}-linux-{arch}");
        download(&dir, &tag, &name).await?;
        let new = unpack(&dir, &tag, &name).await?;
        not_in_call()?; // one may have started during the download
        swap(exe, &new).context("replacing the program")
    }
    .await;
    std::fs::remove_dir_all(&dir).ok();
    r?;
    info!("updated from v{CURRENT} to {tag}; restarting");
    Ok(())
}

async fn download(dir: &Path, tag: &str, name: &str) -> Result<()> {
    for file in ["SHA256SUMS", &format!("{name}.tar.gz")] {
        let url = format!("https://github.com/{REPO}/releases/download/{tag}/{file}");
        run_for(DOWNLOAD_LIMIT, "curl", &["-fsSL", "--proto", "=https", "-o", text(&dir.join(file))?, &url]).await?;
    }
    Ok(())
}

/// Check the archive against SHA256SUMS, unpack the program, and check it runs on this machine.
async fn unpack(dir: &Path, tag: &str, name: &str) -> Result<PathBuf> {
    let file = format!("{name}.tar.gz");
    let archive = dir.join(&file);
    let sums = std::fs::read_to_string(dir.join("SHA256SUMS"))?;
    let want = sums
        .lines()
        .filter_map(|l| l.split_once("  "))
        .find(|(_, f)| *f == file)
        .ok_or_else(|| anyhow!("{file} is not in SHA256SUMS"))?
        .0;
    let got = run_for(DOWNLOAD_LIMIT, "sha256sum", &[text(&archive)?]).await?;
    if String::from_utf8_lossy(&got).split_whitespace().next() != Some(want) {
        return Err(anyhow!("the download is damaged: its checksum doesn't match"));
    }
    let program = format!("{name}/dist/bluetooth-audio-mixer");
    run_for(DOWNLOAD_LIMIT, "tar", &["-xzf", text(&archive)?, "-C", text(dir)?, &program]).await?;
    let new = dir.join(program);
    let says = run(text(&new)?, &["--version"]).await.context("the new version doesn't run on this machine")?;
    if format!("v{}", String::from_utf8_lossy(&says).trim()) != tag {
        return Err(anyhow!("the new program is not {tag}"));
    }
    Ok(new)
}

/// Put `new` in place of `exe`, keeping the old program as `<exe>.old`.
fn swap(exe: &Path, new: &Path) -> std::io::Result<()> {
    std::fs::File::open(new)?.sync_all()?;
    std::fs::copy(exe, exe.with_extension("old"))?;
    std::fs::rename(new, exe)?;
    // Flush the rename too, as write_atomic does.
    if let Some(d) = exe.parent().and_then(|d| std::fs::File::open(d).ok()) {
        d.sync_all().ok();
    }
    Ok(())
}

fn text(p: &Path) -> Result<&str> {
    p.to_str().ok_or_else(|| anyhow!("{p:?} is not UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bam-update-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn versions() {
        assert!(is_newer("v1.0.10", "1.0.9"));
        assert!(is_newer("v2.0.0", "1.9.9"));
        assert!(!is_newer("v1.0.4", "1.0.4"));
        assert!(!is_newer("v1.0.3", "1.0.4"));
        for bad in ["", "1.0.0", "v1.0", "v1.0.0.0", "v1.0.0-rc1", "v1.0.+1", "v1..0", "v1.0.0/../x"] {
            assert_eq!(version(bad), None, "{bad}");
        }
    }

    #[test]
    fn outdated_settings() {
        let config = scratch("settings");
        assert!(outdated(&config).is_empty(), "not a user install");
        for (file, text) in SETTINGS {
            std::fs::create_dir_all(config.join(file).parent().unwrap()).unwrap();
            std::fs::write(config.join(file), text).unwrap();
        }
        assert!(outdated(&config).is_empty());
        std::fs::write(config.join(SETTINGS[2].0), "old").unwrap();
        assert_eq!(outdated(&config), [SETTINGS[2].0]);
        std::fs::remove_dir_all(config).ok();
    }

    #[tokio::test]
    async fn unpacks_only_a_good_release_and_swaps_it_in() {
        let dir = scratch("install");
        let name = "bluetooth-audio-mixer-v9.0.0-linux-amd64";
        // A release archive whose program is a script that knows its version.
        let make = "cd \"$1\" && mkdir -p src/$2/dist && printf '#!/bin/sh\\necho 9.0.0\\n' > src/$2/dist/bluetooth-audio-mixer \
            && chmod 755 src/$2/dist/bluetooth-audio-mixer && tar -C src -czf $2.tar.gz $2 && sha256sum $2.tar.gz > SHA256SUMS";
        run("sh", &["-c", make, "sh", text(&dir).unwrap(), name]).await.unwrap();

        let e = unpack(&dir, "v9.0.1", name).await.unwrap_err();
        assert!(e.to_string().contains("not v9.0.1"), "{e}");
        let new = unpack(&dir, "v9.0.0", name).await.unwrap();

        let exe = dir.join("bluetooth-audio-mixer");
        std::fs::write(&exe, "old program").unwrap();
        swap(&exe, &new).unwrap();
        assert_eq!(run(text(&exe).unwrap(), &[]).await.unwrap(), b"9.0.0\n");
        assert_eq!(std::fs::read_to_string(dir.join("bluetooth-audio-mixer.old")).unwrap(), "old program");

        std::fs::write(dir.join(format!("{name}.tar.gz")), "cut short").unwrap();
        let e = unpack(&dir, "v9.0.0", name).await.unwrap_err();
        assert!(e.to_string().contains("damaged"), "{e}");
        std::fs::write(dir.join("SHA256SUMS"), "").unwrap();
        let e = unpack(&dir, "v9.0.0", name).await.unwrap_err();
        assert!(e.to_string().contains("not in SHA256SUMS"), "{e}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Needs the network: `cargo test -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn github_release_downloads() {
        let dir = scratch("github");
        let tag = latest().await.unwrap();
        let name = format!("bluetooth-audio-mixer-{tag}-linux-{}", arch().unwrap());
        download(&dir, &tag, &name).await.unwrap();
        run("sh", &["-c", "cd \"$1\" && sha256sum -c --ignore-missing SHA256SUMS", "sh", text(&dir).unwrap()]).await.unwrap();
        std::fs::remove_dir_all(dir).ok();
    }
}
