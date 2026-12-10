"""The private RPC broker must authenticate its peer before sending project data."""
import os
from pathlib import Path
import stat
import struct
import tempfile
import unittest
from unittest.mock import Mock, patch

import local_rpc


@unittest.skipUnless(hasattr(os,'geteuid'), 'Unix broker')
class LocalRpcOwnerCheck(unittest.TestCase):
    def test_private_directory_rejects_symlink_or_public_permissions(self):
        with tempfile.TemporaryDirectory() as root:
            base=Path(root)/'private';base.mkdir(mode=0o700)
            path=base/'broker.sock'
            local_rpc.check_private_path(path,socket_required=False)
            base.chmod(0o755)
            with self.assertRaises(PermissionError):local_rpc.check_private_path(path,socket_required=False)
            base.chmod(0o700)
            alias=Path(root)/'alias';alias.symlink_to(base,target_is_directory=True)
            with self.assertRaises(PermissionError):local_rpc.check_private_path(alias/'broker.sock',socket_required=False)

    @unittest.skipUnless(hasattr(local_rpc.socket,'SO_PEERCRED'), 'Linux credential API')
    def test_connected_peer_uid_is_authoritative(self):
        stream=Mock()
        stream.getsockopt.return_value=struct.pack('3i',123,os.geteuid(),os.getegid())
        local_rpc.check_peer(stream)
        stream.getsockopt.return_value=struct.pack('3i',123,os.geteuid()+1,os.getegid())
        with self.assertRaises(PermissionError):local_rpc.check_peer(stream)

    def test_failed_owner_check_sends_nothing_and_never_returns_fallback(self):
        stream=Mock();workbench=Mock();workbench.STATE=Path('/synthetic/state')
        with patch.object(local_rpc,'wb',return_value=workbench),patch.object(local_rpc,'SERVER_STATE',None), \
             patch.object(local_rpc,'address',return_value=Path('/synthetic/broker.sock')), \
             patch.object(local_rpc,'check_private_path'),patch.object(local_rpc.socket,'socket',return_value=stream), \
             patch.object(local_rpc,'check_peer',side_effect=PermissionError('wrong uid')):
            with self.assertRaises(PermissionError):local_rpc.request('project','capture',{'secret':'payload'})
        stream.sendall.assert_not_called();stream.close.assert_called_once()

    def test_missing_broker_is_the_only_path_validation_fallback(self):
        workbench=Mock();workbench.STATE=Path('/synthetic/state')
        with patch.object(local_rpc,'wb',return_value=workbench),patch.object(local_rpc,'SERVER_STATE',None), \
             patch.object(local_rpc,'check_private_path',side_effect=FileNotFoundError):
            self.assertIsNone(local_rpc.request('project','capture',{}))


if __name__=='__main__':unittest.main()
