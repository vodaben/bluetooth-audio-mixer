#!/usr/bin/env python3
# Mock PipeWire Telephony (session bus) + mock PipeWire ModemManager client (system bus).
import os, sys, dbus, dbus.service, dbus.mainloop.glib
from gi.repository import GLib
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
sess = dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"])
sysb = dbus.bus.BusConnection(os.environ["DBUS_SYSTEM_BUS_ADDRESS"])
log = []
def ev(*a):
    s = " ".join(str(x) for x in a); log.append(s); print("  ", s, flush=True)

TEL = "org.pipewire.Telephony"; ROOT = "/org/pipewire/Telephony"
AGI = "org.pipewire.Telephony.AudioGateway1"; CALLI = "org.pipewire.Telephony.Call1"
calls = {}  # path -> props
class Root(dbus.service.Object):
    @dbus.service.method("org.freedesktop.DBus.ObjectManager", out_signature="a{oa{sa{sv}}}")
    def GetManagedObjects(self):
        objs = {ROOT + "/ag0": {AGI: {"Address": "00:11:22:33:44:55"}}}
        for p, pr in calls.items(): objs[p] = {CALLI: dict(pr)}
        return objs
class AG(dbus.service.Object):
    @dbus.service.method(AGI, in_signature="s")
    def Dial(self, n):
        ev("TEL Dial", n); add_call(n, "dialing")
        GLib.timeout_add(300, lambda: set_state(ROOT + "/ag0/call%d" % (cnt[0]-1), "alerting") and False)
    @dbus.service.method(AGI, in_signature="s")
    def SendTones(self, t): ev("TEL SendTones", t)
class Call(dbus.service.Object):
    @dbus.service.method(CALLI, in_signature="", out_signature="")
    def Answer(self): ev("TEL Answer", self._object_path); set_state(self._object_path, "active")
    @dbus.service.method(CALLI)
    def Hangup(self): ev("TEL Hangup", self._object_path); drop_call(self._object_path)
cnt = [0]; objs = {}
def add_call(num, state):
    p = ROOT + "/ag0/call%d" % cnt[0]; cnt[0] += 1
    calls[p] = {"LineIdentification": num, "State": state, "Multiparty": False}
    objs[p] = Call(sess, p); return p
def set_state(p, st): calls[p]["State"] = st; return True
def drop_call(p): calls.pop(p, None); objs.pop(p).remove_from_connection()
sess.request_name(TEL); Root(sess, ROOT); AG(sess, ROOT + "/ag0")

# ---- mock PipeWire modemmanager.c client ----
MM = "org.freedesktop.ModemManager1"; VOICE = MM + ".Modem.Voice"; CALL = MM + ".Call"
mm_calls = {}
def getall(path):
    props = sysb.get_object(MM, path).GetAll(CALL, dbus_interface="org.freedesktop.DBus.Properties")
    mm_calls[str(path)] = int(props["State"])
    ev("MM CallAdded", path, "state", int(props["State"]), "dir", int(props["Direction"]), "number", str(props["Number"]))
sysb.add_signal_receiver(lambda p: getall(p), "CallAdded", VOICE, MM)
sysb.add_signal_receiver(lambda p: (ev("MM CallDeleted", p), mm_calls.pop(str(p), None)), "CallDeleted", VOICE, MM)
def sc(old, new, reason, path=None):
    mm_calls[str(path)] = int(new); ev("MM StateChanged", path, int(old), "->", int(new))
sysb.add_signal_receiver(sc, "StateChanged", CALL, MM, path_keyword="path")

def step(f, ms):
    GLib.timeout_add(ms, lambda: (f(), False)[1])
def check_modem():
    om = sysb.get_object(MM, "/org/freedesktop/ModemManager1").GetManagedObjects(dbus_interface="org.freedesktop.DBus.ObjectManager")
    m = om["/org/freedesktop/ModemManager1/Modem/0"]
    ev("MM modem Device", m[MM + ".Modem"]["Device"], "State", int(m[MM + ".Modem"]["State"]), "Reg", int(m[MM + ".Modem.Modem3gpp"]["RegistrationState"]))
def mm(path, method, *a):
    getattr(sysb.get_object(MM, path), method)(*a, dbus_interface=CALL if "Call/" in path else VOICE)
def ringing(): return [p for p, s in mm_calls.items() if s == 3]
def active(): return [p for p, s in mm_calls.items() if s == 4]

step(check_modem, 300)
step(lambda: (ev("--- phone: incoming call"), add_call("+85200000000", "incoming")), 600)
step(lambda: (ev("--- car: ATA"), mm(ringing()[0], "Accept")), 1500)
step(lambda: (ev("--- car: AT+VTS=5"), mm(active()[0], "SendDtmf", "5")), 2300)
step(lambda: (ev("--- car: AT+CHUP"), mm(active()[0], "Hangup")), 2800)
step(lambda: (ev("--- car: ATD"), ev("MM CreateCall ->", sysb.get_object(MM, "/org/freedesktop/ModemManager1/Modem/0").CreateCall({"number": "12345"}, dbus_interface=VOICE))), 3800)
step(lambda: (ev("--- phone: remote answers"), set_state(ROOT + "/ag0/call1", "active")), 5000)
step(lambda: (ev("--- phone: remote hangs up"), drop_call(ROOT + "/ag0/call1")), 6000)
step(lambda: (ev("--- phone: incoming, caller gives up"), add_call("withheld", "incoming")), 7000)
step(lambda: drop_call(ROOT + "/ag0/call2"), 8000)
step(lambda: (ev("--- remaining MM calls:", dict(mm_calls)), loop.quit()), 9000)
loop = GLib.MainLoop(); loop.run()
