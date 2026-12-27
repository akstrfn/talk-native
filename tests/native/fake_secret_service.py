"""Synthetic Secret Service for scripts/private-dbus-test.sh; never use a real keyring."""

import os
import pathlib
import re
import stat
import subprocess
import sys

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib


ROOT = '/org/freedesktop/secrets'
COLLECTION = ROOT + '/collection/fixture'
ITEM = COLLECTION + '/one'
SESSION = ROOT + '/session/fixture'
SERVICE = 'org.freedesktop.Secret.Service'
COL = 'org.freedesktop.Secret.Collection'
IT = 'org.freedesktop.Secret.Item'
APP = 'NextcloudTalkQtNative'
TYPE = 'text/plain; charset=utf-8'
REPLACE_EXISTING = 2


def require(condition):
    if not condition:
        raise RuntimeError('invalid synthetic Secret Service contract')


def guard_replacement_owner(obj, operation):
    swap = getattr(obj, 'swap', None)
    if getattr(obj, 'armed_calls', None) is not None and (obj.root / 'owner-swap').exists():
        swap['violations'].append(operation)
        raise RuntimeError('replacement owner received pinned call')


class Service(dbus.service.Object):
    def maybe_swap_owner(self):
        swap = getattr(self, 'swap', None)
        if swap is None or swap['swapped'] or not (self.root / 'owner-swap').exists():
            return
        swap['swapped'] = True
        new_bus = swap['new_bus']
        require(new_bus.request_name('org.freedesktop.secrets', REPLACE_EXISTING) == 1)
        require(new_bus.get_name_owner('org.freedesktop.secrets') == new_bus.get_unique_name())

    @dbus.service.method(SERVICE, 's', 'o')
    def ReadAlias(self, alias):
        guard_replacement_owner(self, 'ReadAlias')
        self.maybe_swap_owner()
        require(alias in ('default', 'session'))
        if alias == 'session' and not (self.root / 'transient').exists():
            return ROOT + '/collection/session'
        return COLLECTION

    @dbus.service.method(SERVICE, 'sv', 'vo', sender_keyword='sender')
    def OpenSession(self, algorithm, options, sender=None):
        guard_replacement_owner(self, 'OpenSession')
        require(algorithm == 'plain' and options == '' and options.variant_level == 1)
        require(sender not in self.sessions)
        self.sessions.add(sender)
        key = self.queries[sender]['account-id']
        if key == 'nonempty-string':
            return dbus.String('unexpected', variant_level=1), SESSION
        if key == 'nonempty-bytes':
            return dbus.ByteArray(b'\x00', variant_level=1), SESSION
        if key == 'wrong-array':
            return dbus.Array([], signature='s', variant_level=1), SESSION
        if key == 'oversized-array':
            return dbus.Array([dbus.Byte(7)] * 4600, signature='y', variant_level=1), SESSION
        if (self.root / 'kwallet').exists():
            return dbus.ByteArray(b'', variant_level=1), SESSION
        return dbus.String('', variant_level=1), SESSION


class Collection(dbus.service.Object):
    @dbus.service.method(COL, 'a{ss}', 'ao', sender_keyword='sender')
    def SearchItems(self, attrs, sender=None):
        guard_replacement_owner(self, 'SearchItems')
        key = attrs['account-id']
        require(attrs == {'application': APP, 'account-id': key})
        if key == 'locked':
            raise dbus.exceptions.DBusException('locked', name='org.freedesktop.Secret.Error.IsLocked')
        if key == 'ambiguous':
            return [ITEM, ITEM + '_other']
        self.queries[sender] = dict(attrs)
        if key == 'many-items':
            return [f'{ITEM}_{index:03}' for index in range(128)]
        if key == 'owner-pinned':
            require(self.swap['swapped'])
            return [ITEM]
        return [ITEM] if key in self.items else []

    @dbus.service.method(COL, 'a{sv}(oayays)b', 'oo', sender_keyword='sender', byte_arrays=True)
    def CreateItem(self, props, secret, replace, sender=None):
        guard_replacement_owner(self, 'CreateItem')
        attrs = self.queries[sender]
        key = attrs['account-id']
        require(not replace and key not in self.items)
        require(props == {IT + '.Attributes': attrs, IT + '.Label': f'{APP} ({key})'})
        require(props[IT + '.Attributes'].signature == 'ss')
        require(sender in self.sessions and secret[0] == SESSION and not secret[1] and secret[3] == TYPE)
        if key == 'prompt':
            return '/', ROOT + '/prompt/no'
        self.items[key] = bytes(secret[2])
        return ITEM, '/'


class Item(dbus.service.Object):
    @dbus.service.method(IT, 'o', '(oayays)', sender_keyword='sender')
    def GetSecret(self, session, sender=None):
        guard_replacement_owner(self, 'GetSecret')
        key = self.queries[sender]['account-id']
        require(session == SESSION and sender in self.sessions)
        if key == 'owner-pinned':
            require(self.swap['swapped'])
            return SESSION, dbus.ByteArray(b''), dbus.ByteArray(b'pinned'), TYPE
        return (SESSION if key != 'wrong-session' else '/unrelated',
                dbus.ByteArray(b''), dbus.ByteArray(self.items[key]), TYPE)

    @dbus.service.method(IT, '(oayays)', '', sender_keyword='sender', byte_arrays=True)
    def SetSecret(self, secret, sender=None):
        guard_replacement_owner(self, 'SetSecret')
        key = self.queries[sender]['account-id']
        require(sender in self.sessions and secret[0] == SESSION and not secret[1] and secret[3] == TYPE)
        require(key == 'demo' and key in self.items)
        self.items[key] = bytes(secret[2])

    @dbus.service.method(IT, '', 'o', sender_keyword='sender')
    def Delete(self, sender=None):
        guard_replacement_owner(self, 'Delete')
        key = self.queries[sender]['account-id']
        if key == 'delete-prompt':
            return ROOT + '/prompt/no'
        del self.items[key]
        return '/'


def export_service(connection, root, state):
    service = Service(connection, ROOT)
    collection = Collection(connection, COLLECTION)
    item = Item(connection, ITEM)
    for obj in (service, collection, item):
        obj.root = root
        obj.sessions = state['sessions']
        obj.queries = state['queries']
        obj.swap = state['swap']
    collection.items = item.items = state['items']
    return service, collection, item


def main():
    root = pathlib.Path(os.environ['TALK_TEST_ROOT'])
    address = os.environ['DBUS_SESSION_BUS_ADDRESS']
    socket = root / 'run' / 'bus'
    require(re.fullmatch(r'/tmp/talk-private-bus\.[a-zA-Z0-9]{8}', str(root)))
    require(re.fullmatch(re.escape('unix:path=' + str(socket)) + r'(,guid=[a-fA-F0-9]{32})?', address))
    for directory in (root, root / 'run'):
        info = directory.lstat()
        require(info.st_uid == os.getuid() and stat.S_ISDIR(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o700)
    require(stat.S_ISSOCK(socket.lstat().st_mode) and socket.lstat().st_uid == os.getuid())
    DBusGMainLoop(set_as_default=True)
    bus = dbus.bus.BusConnection(address)
    name = dbus.service.BusName('org.freedesktop.secrets', bus=bus,
                                allow_replacement=True, do_not_queue=True)
    bus2 = dbus.bus.BusConnection(address)
    state = {
        'sessions': set(),
        'queries': {},
        'items': {'wrong-session': b'synthetic', 'delete-prompt': b'synthetic'},
        'swap': {'swapped': False, 'violations': [], 'new_bus': bus2},
    }
    service, collection, item = export_service(bus, root, state)
    service2, collection2, item2 = export_service(bus2, root, state)
    for obj in (service2, collection2, item2):
        obj.armed_calls = []
    loop = GLib.MainLoop()
    child = subprocess.Popen(sys.argv[1:])

    def finished(pid, status):
        child.returncode = os.waitstatus_to_exitcode(status)
        loop.quit()

    GLib.child_watch_add(GLib.PRIORITY_DEFAULT, child.pid, finished)
    try:
        loop.run()
    finally:
        if child.returncode is None:
            child.kill()
            child.wait()
    require(not state['swap']['violations'])
    require(set(item.items) == {'wrong-session', 'delete-prompt'})
    return child.returncode


if __name__ == '__main__':
    sys.exit(main())
