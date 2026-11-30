#!/usr/bin/env python3
"""Exercise the real advertiser callbacks without a radio or system bus."""
import ast
import contextlib
import io
from pathlib import Path
import sys
from types import SimpleNamespace
import unittest

source = Path(sys.argv.pop(1)).read_text()
main = next(n for n in ast.parse(source).body if isinstance(n, ast.FunctionDef) and n.name == 'main')


class AdvertisementTests(unittest.TestCase):
    def setUp(self):
        self.calls = []
        self.pending = []
        self.receivers = {}
        self.timers = {}
        self.signals = {}
        self.active = 0
        self.defer = False
        self.release = None
        self.stdout = contextlib.redirect_stdout(io.StringIO())
        self.stdout.__enter__()
        self.addCleanup(self.stdout.__exit__, None, None, None)

        def register(path, options, **callbacks):
            self.calls.append(path)
            self.pending.append(callbacks)
            if not self.defer:
                self.active = 1
                callbacks['reply_handler']()

        def unregister(path, **kwargs):
            self.active = 0
            self.release()

        def advert(bus, path, release):
            self.release = release
            return object()

        manager = SimpleNamespace(RegisterAdvertisement=register,
                                  UnregisterAdvertisement=unregister,
                                  Get=lambda *args, **kwargs: self.active)
        bus = SimpleNamespace(get_object=lambda *a, **kw: manager,
                              add_signal_receiver=lambda fn, **kw: self.receivers.update({kw['signal_name']: fn}))
        dbus = SimpleNamespace(
            mainloop=SimpleNamespace(glib=SimpleNamespace(DBusGMainLoop=lambda **kw: None)),
            SystemBus=lambda: bus, Interface=lambda obj, name: obj,
            Dictionary=lambda d, **kw: d,
        )
        glib = SimpleNamespace(
            MainLoop=lambda: SimpleNamespace(run=lambda: None, quit=lambda: None),
            timeout_add_seconds=lambda interval, fn: self.timers.update({interval: fn}),
            unix_signal_add=lambda priority, sig, fn: self.signals.update({sig: fn}),
            PRIORITY_DEFAULT=0,
        )
        scope = dict(dbus=dbus, GLib=glib, Advertisement=advert,
                     PATH='/owned/advertisement', ADAPTER='/org/bluez/hci0',
                     signal=SimpleNamespace(SIGINT=2, SIGTERM=15), sys=sys)
        exec(compile(ast.fix_missing_locations(ast.Module(body=[main], type_ignores=[])), 'advertiser', 'exec'), scope)
        scope['main']()

    def test_healthy_advertisement_is_not_restarted_by_timers(self):
        self.timers[3]()
        self.timers[30]()
        self.assertEqual(len(self.calls), 1)

    def test_bluez_restart_registers_again_and_ignores_old_reply(self):
        old = self.pending[0]
        self.defer = True
        changed = self.receivers['NameOwnerChanged']
        changed('org.bluez', ':old', '')
        changed('org.bluez', '', ':new')
        old['reply_handler']()
        old['error_handler'](Exception('reply from the old BlueZ owner'))
        self.timers[3]()
        self.assertEqual(len(self.calls), 2, 'old reply must not start or suppress an additional registration')
        self.pending[-1]['reply_handler']()
        self.timers[3]()
        self.assertEqual(len(self.calls), 2)

    def test_power_cycle_and_lost_instance_recover(self):
        changed = self.receivers['PropertiesChanged']
        changed('org.bluez.Adapter1', {'Powered': False}, [])
        changed('org.bluez.Adapter1', {'Powered': True}, [])
        self.assertEqual(len(self.calls), 2)
        changed('org.bluez.LEAdvertisingManager1', {'ActiveInstances': 0}, [])
        self.assertEqual(len(self.calls), 3)

    def test_sleep_pauses_registration_and_resume_rearms_it(self):
        sleeping = self.receivers['PrepareForSleep']
        sleeping(True)
        self.timers[3]()
        self.timers[30]()
        self.assertEqual(len(self.calls), 1)
        sleeping(False)
        self.assertEqual(len(self.calls), 2)

    def test_watchdog_recovers_a_missing_advertisement_without_signals(self):
        self.active = 0
        self.timers[30]()
        self.assertEqual(len(self.calls), 2)

    def test_pending_registration_is_not_duplicated(self):
        self.defer = True
        self.release()
        self.timers[3]()
        self.timers[3]()
        self.assertEqual(len(self.calls), 2)
        self.pending[-1]['reply_handler']()
        self.timers[3]()
        self.assertEqual(len(self.calls), 2)

    def test_existing_owned_advertisement_is_not_treated_as_lost(self):
        self.defer = True
        self.release()
        self.timers[3]()
        error = SimpleNamespace(get_dbus_name=lambda: 'org.bluez.Error.AlreadyExists')
        self.pending[-1]['error_handler'](error)
        self.timers[3]()
        self.assertEqual(len(self.calls), 2)

    def test_stop_cannot_rearm_after_bluez_release(self):
        self.signals[15]()
        self.assertFalse(self.timers[3]())
        self.assertFalse(self.timers[30]())
        self.receivers['NameOwnerChanged']('org.bluez', ':old', ':new')
        self.assertEqual(len(self.calls), 1)


unittest.main()
