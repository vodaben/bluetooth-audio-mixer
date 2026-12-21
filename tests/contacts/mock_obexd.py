#!/usr/bin/env python3
# Mock of BlueZ's obexd PBAP client on the session bus: a phone with 2 contacts (plus the
# owner card) and 1 missed call, no other call history.
import os, dbus, dbus.service, dbus.mainloop.glib
from gi.repository import GLib
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
name = dbus.service.BusName("org.bluez.obex", bus)
DATA = {
    "pb": "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Owner\r\nEND:VCARD\r\n"
          "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Alice Example\r\nTEL:+85200000001\r\nEND:VCARD\r\n"
          "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Bob Example\r\nTEL:+85200000002\r\nEND:VCARD\r\n",
    "mch": "BEGIN:VCARD\r\nVERSION:3.0\r\nTEL:+85200000001\r\nX-IRMC-CALL-DATETIME;MISSED:20261208T090000\r\nEND:VCARD\r\n",
}
N = [0]
class Transfer(dbus.service.Object):
    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="ss", out_signature="v")
    def Get(self, i, p): return "complete"
class Session(dbus.service.Object):
    folder = None
    @dbus.service.method("org.bluez.obex.PhonebookAccess1", in_signature="ss")
    def Select(self, loc, f): print("Select", loc, f, flush=True); self.folder = f
    @dbus.service.method("org.bluez.obex.PhonebookAccess1", in_signature="sa{sv}", out_signature="oa{sv}")
    def PullAll(self, target, filters):
        if self.folder not in DATA:
            raise dbus.exceptions.DBusException("Not Found", name="org.bluez.obex.Error.Failed")
        open(target, "w", newline="").write(DATA[self.folder])
        N[0] += 1; path = "%s/transfer%d" % (self._object_path, N[0])
        Transfer(bus, path)
        return (path, {})
class Client(dbus.service.Object):
    @dbus.service.method("org.bluez.obex.Client1", in_signature="sa{sv}", out_signature="o")
    def CreateSession(self, dest, args):
        print("CreateSession", dest, dict(args), flush=True)
        N[0] += 1; path = "/org/bluez/obex/client/session%d" % N[0]
        Session(bus, path); return path
    @dbus.service.method("org.bluez.obex.Client1", in_signature="o")
    def RemoveSession(self, p): print("RemoveSession", p, flush=True)
Client(bus, "/org/bluez/obex")
GLib.MainLoop().run()
