"""Offline port-broker regressions: stdlib only, no Docker or external network."""
import importlib.util
from pathlib import Path
import socket
import unittest
from unittest.mock import Mock, call, patch

spec = importlib.util.spec_from_file_location(
    'broker', Path(__file__).resolve().parents[1] / 'src/broker.py')
broker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(broker)


class LoopbackTests(unittest.TestCase):
    def test_ipv4_is_preferred_without_dns_or_an_ipv6_attempt(self):
        ipv4 = Mock()
        with patch.object(broker.socket, 'socket', return_value=ipv4) as create, \
                patch.object(broker.socket, 'getaddrinfo', side_effect=AssertionError('DNS')), \
                patch.object(broker.time, 'monotonic', side_effect=[100, 101]):
            self.assertIs(broker.connect_loopback(3003), ipv4)
        create.assert_called_once_with(socket.AF_INET, socket.SOCK_STREAM)
        ipv4.connect.assert_called_once_with(('127.0.0.1', 3003))
        ipv4.settimeout.assert_called_once_with(9)
        ipv4.close.assert_not_called()

    def test_ipv6_fallback_uses_only_the_remaining_deadline_and_closes_ipv4(self):
        ipv4, ipv6 = Mock(), Mock()
        ipv4.connect.side_effect = ConnectionRefusedError()
        with patch.object(broker.socket, 'socket', side_effect=[ipv4, ipv6]) as create, \
                patch.object(broker.socket, 'getaddrinfo', side_effect=AssertionError('DNS')), \
                patch.object(broker.time, 'monotonic', side_effect=[100, 101, 104]):
            self.assertIs(broker.connect_loopback(3003), ipv6)
        self.assertEqual(create.call_args_list, [
            call(socket.AF_INET, socket.SOCK_STREAM),
            call(socket.AF_INET6, socket.SOCK_STREAM)])
        ipv4.close.assert_called_once()
        ipv4.settimeout.assert_called_once_with(9)
        ipv6.settimeout.assert_called_once_with(6)
        ipv6.connect.assert_called_once_with(('::1', 3003))
        ipv6.close.assert_not_called()

    def test_expired_total_deadline_does_not_start_another_attempt(self):
        ipv4 = Mock()
        ipv4.connect.side_effect = TimeoutError()
        with patch.object(broker.socket, 'socket', return_value=ipv4) as create, \
                patch.object(broker.time, 'monotonic', side_effect=[100, 101, 110]):
            with self.assertRaises(TimeoutError):
                broker.connect_loopback(3003)
        create.assert_called_once()
        ipv4.close.assert_called_once()

    def test_both_failures_close_both_sockets(self):
        ipv4, ipv6 = Mock(), Mock()
        ipv4.connect.side_effect = ConnectionRefusedError('IPv4')
        ipv6.connect.side_effect = ConnectionRefusedError('IPv6')
        with patch.object(broker.socket, 'socket', side_effect=[ipv4, ipv6]):
            with self.assertRaisesRegex(ConnectionRefusedError, 'IPv6'):
                broker.connect_loopback(3003)
        ipv4.close.assert_called_once()
        ipv6.close.assert_called_once()

    def test_reaches_an_ipv6_only_listener(self):
        with socket.socket(socket.AF_INET6, socket.SOCK_STREAM) as listener:
            listener.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
            listener.bind(('::1', 0))
            listener.listen(1)
            port = listener.getsockname()[1]
            with broker.connect_loopback(port) as client:
                self.assertEqual(client.family, socket.AF_INET6)
                peer, _ = listener.accept()
                with peer:
                    peer.sendall(b'ipv6')
                    self.assertEqual(client.recv(4), b'ipv6')


if __name__ == '__main__':
    unittest.main()
