//! AT commands of the hands-free profile (HFP 1.8): line framing and the few parsers the relay needs.

/// Codec ids used by AT+BAC and +BCS.
pub const CVSD: u8 = 1;
pub const MSBC: u8 = 2;

// Features we announce in AT+BRSF toward the phone (we are its hands-free unit).
pub const HF_3WAY: u32 = 1 << 1;
pub const HF_CLIP: u32 = 1 << 2;
pub const HF_VOICE_RECOGNITION: u32 = 1 << 3;
pub const HF_REMOTE_VOLUME: u32 = 1 << 4;
pub const HF_ENHANCED_STATUS: u32 = 1 << 5;
pub const HF_CODEC_NEGOTIATION: u32 = 1 << 7;
pub const HF_FEATURES: u32 =
    HF_3WAY | HF_CLIP | HF_VOICE_RECOGNITION | HF_REMOTE_VOLUME | HF_ENHANCED_STATUS | HF_CODEC_NEGOTIATION;

// Features we announce in +BRSF toward the car (we are its audio gateway, the "phone").
// No in-band ringing: the car plays its own ring tone.
pub const AG_3WAY: u32 = 1 << 0;
pub const AG_EC_NR: u32 = 1 << 1;
pub const AG_VOICE_RECOGNITION: u32 = 1 << 2;
pub const AG_REJECT: u32 = 1 << 5;
pub const AG_ENHANCED_STATUS: u32 = 1 << 6;
pub const AG_EXTENDED_ERRORS: u32 = 1 << 8;
pub const AG_CODEC_NEGOTIATION: u32 = 1 << 9;
pub const AG_FEATURES: u32 =
    AG_3WAY | AG_VOICE_RECOGNITION | AG_REJECT | AG_ENHANCED_STATUS | AG_EXTENDED_ERRORS | AG_CODEC_NEGOTIATION;

// SDP "SupportedFeatures" use a different, shorter bit layout. Bit 5 is wideband speech.
pub const HF_SDP_FEATURES: u16 = 0b11_1110; // 3-way, CLIP, voice recognition, volume, wideband
pub const AG_SDP_FEATURES: u16 = 0b10_0101; // 3-way, voice recognition, wideband

/// The indicators we offer the car, in this order (1-based in +CIEV).
pub const CAR_INDICATORS: [&str; 7] = ["service", "call", "callsetup", "callheld", "signal", "roam", "battchg"];
pub const CAR_CIND: &str = "+CIND: (\"service\",(0,1)),(\"call\",(0,1)),(\"callsetup\",(0-3)),\
(\"callheld\",(0-2)),(\"signal\",(0-5)),(\"roam\",(0,1)),(\"battchg\",(0-5))";

/// Splits RFCOMM bytes into lines. A command ends with \r; a response is wrapped in \r\n.
#[derive(Default)]
pub struct LineReader {
    buf: Vec<u8>,
}

impl LineReader {
    pub fn push(&mut self, data: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        for &b in data {
            if b == b'\r' || b == b'\n' {
                let line = String::from_utf8_lossy(&self.buf).trim().to_string();
                self.buf.clear();
                if !line.is_empty() {
                    out.push(line);
                }
            } else if self.buf.len() < 1024 {
                self.buf.push(b);
            }
        }
        out
    }
}

/// A result code that ends the response to a command.
pub fn is_final(line: &str) -> bool {
    matches!(line, "OK" | "ERROR" | "NO CARRIER" | "BUSY" | "NO ANSWER" | "DELAYED" | "BLACKLISTED")
        || line.starts_with("+CME ERROR")
}

/// The prefix of the information lines a command answers with: "AT+CLCC" -> "+CLCC:".
pub fn response_prefix(cmd: &str) -> Option<String> {
    let rest = cmd.get(2..)?;
    if !rest.starts_with('+') {
        return None;
    }
    let name: String = rest.chars().take_while(|c| *c != '=' && *c != '?').collect();
    Some(format!("{}:", name.to_ascii_uppercase()))
}

/// The text after a "+NAME:" prefix, trimmed: value("+CIEV: 2,1", "+CIEV") == Some("2,1").
pub fn value<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(name)?;
    let rest = rest.strip_prefix(':')?;
    Some(rest.trim())
}

/// "1, 2,3" -> [1, 2, 3]; items that aren't numbers are skipped.
pub fn numbers(s: &str) -> Vec<u32> {
    s.split(',').filter_map(|x| x.trim().parse().ok()).collect()
}

/// Indicator names from a "+CIND: (...)" test response, in order.
pub fn indicator_names(line: &str) -> Vec<String> {
    line.split('"').skip(1).step_by(2).map(|n| canonical(n).to_string()).collect()
}

/// Some phones spell indicators differently.
fn canonical(name: &str) -> &str {
    match name {
        "call_setup" => "callsetup",
        "callheld" | "call_held" | "held" => "callheld",
        n => n,
    }
}

/// AT+CMER=3,0,0,1 turns indicator events on; the 4th field is the switch.
pub fn cmer_enables_events(args: &str) -> bool {
    args.split(',').nth(3).map(str::trim) == Some("1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        let mut r = LineReader::default();
        assert_eq!(r.push(b"\r\n+BRSF: 871\r\n\r\nO"), vec!["+BRSF: 871"]);
        assert_eq!(r.push(b"K\r\n"), vec!["OK"]);
        assert_eq!(r.push(b"AT+BRSF=190\rAT+BAC=1,2\r"), vec!["AT+BRSF=190", "AT+BAC=1,2"]);
    }

    #[test]
    fn prefixes() {
        assert_eq!(response_prefix("AT+CLCC").as_deref(), Some("+CLCC:"));
        assert_eq!(response_prefix("AT+CIND=?").as_deref(), Some("+CIND:"));
        assert_eq!(response_prefix("AT+cops?").as_deref(), Some("+COPS:"));
        assert_eq!(response_prefix("AT+VTS=1").as_deref(), Some("+VTS:"));
        assert_eq!(response_prefix("ATA"), None);
        assert_eq!(response_prefix("ATD123;"), None);
    }

    #[test]
    fn values() {
        assert_eq!(value("+CIEV: 2,1", "+CIEV"), Some("2,1"));
        assert_eq!(value("+CIEV:3,0", "+CIEV"), Some("3,0"));
        assert_eq!(value("+CIEVX: 1", "+CIEV"), None);
        assert_eq!(numbers("1, 2,x,3"), vec![1, 2, 3]);
        assert!(is_final("OK") && is_final("+CME ERROR: 30") && !is_final("+CLCC: 1,0,0,0,0"));
        assert!(cmer_enables_events("3,0,0,1") && !cmer_enables_events("3,0,0,0"));
    }

    #[test]
    fn iphone_indicators() {
        let line = r#"+CIND: ("service",(0,1)),("call",(0,1)),("callsetup",(0,3)),("battchg",(0,5)),("signal",(0,5)),("roam",(0,1)),("callheld",(0,2))"#;
        assert_eq!(indicator_names(line), ["service", "call", "callsetup", "battchg", "signal", "roam", "callheld"]);
        assert_eq!(indicator_names(r#"+CIND: ("call_setup",(0-3))"#), ["callsetup"]);
    }
}
