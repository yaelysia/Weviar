import unittest
from unittest.mock import patch

import pigeons_devices


class PigeonsDevicesCheck(unittest.TestCase):
    @patch.object(pigeons_devices, 'call')
    def test_test_connection_passes_only_endpoint_and_login(self, call):
        pigeons_devices.control({'action': 'test', 'peer': 'A' * 64, 'ssh_user': 'test-user'})
        call.assert_called_once_with('Test', ('-Peer', 'a' * 64, '-SshUser', 'test-user'), timeout=80)

    @patch.object(pigeons_devices, 'call')
    def test_bad_endpoint_username_and_port_do_not_start_commands(self, call):
        with self.assertRaises(ValueError):
            pigeons_devices.control({'action': 'test', 'peer': '-V', 'ssh_user': 'user'})
        with self.assertRaises(ValueError):
            pigeons_devices.control({'action': 'test', 'peer': '1' * 64, 'ssh_user': 'user -V'})
        with self.assertRaises(ValueError):
            pigeons_devices.control({'action': 'start', 'ssh_port': True})
        call.assert_not_called()

    @patch.object(pigeons_devices, 'call')
    def test_nondefault_ssh_port_is_preserved(self, call):
        pigeons_devices.control({'action': 'start', 'ssh_port': 22222})
        call.assert_called_once_with('Start', ('-SshPort', '22222'), timeout=68)
