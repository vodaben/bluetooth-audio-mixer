#!/usr/bin/env python3
# Mock of BlueZ's obexd cover art client on the session bus. A picture is a JPEG marker and its
# handle; the handle "bad" gives something that isn't a JPEG.
import dbus, dbus.service, dbus.mainloop.glib
from gi.repository import GLib
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
name = dbus.service.BusName("org.bluez.obex", bus)
N = [0]
class Transfer(dbus.service.Object):
    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="ss", out_signature="v")
    def Get(self, i, p): return "complete"
class Session(dbus.service.Object):
    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="ss", out_signature="v")
    def Get(self, i, p): return "00:00:00:00:00:0A"
    @dbus.service.method("org.bluez.obex.Image1", in_signature="ss", out_signature="oa{sv}")
    def GetThumbnail(self, target, handle):
        print("GetThumbnail", handle, flush=True)
        open(target, "wb").write(b"oops" if handle == "bad" else b"\xff\xd8 " + handle.encode())
        N[0] += 1; path = "%s/transfer%d" % (self._object_path, N[0])
        Transfer(bus, path)
        return (path, {})
class Client(dbus.service.Object):
    @dbus.service.method("org.bluez.obex.Client1", in_signature="sa{sv}", out_signature="o")
    def CreateSession(self, dest, args):
        assert args["Target"] == "bip-avrcp" and isinstance(args["PSM"], dbus.UInt16), args
        print("CreateSession", dest, flush=True)
        N[0] += 1; path = "/org/bluez/obex/client/session%d" % N[0]
        Session(bus, path); return path
    @dbus.service.method("org.bluez.obex.Client1", in_signature="o")
    def RemoveSession(self, p): print("RemoveSession", flush=True)
Client(bus, "/org/bluez/obex")
GLib.MainLoop().run()
