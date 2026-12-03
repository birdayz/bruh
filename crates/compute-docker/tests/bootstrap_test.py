"""Offline image-supervisor tests: no Docker, mounts, root access or network."""
import importlib.util
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

spec = importlib.util.spec_from_file_location('bootstrap', Path(__file__).resolve().parents[1] / 'dind/bootstrap.py')
boot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(boot)


class ImageTests(unittest.TestCase):
    @staticmethod
    def dockerfile(path):
        return path.read_text().replace('\\\n', ' ')

    @staticmethod
    def packages(dockerfile):
        return dockerfile.split('apt-get install -y --no-install-recommends', 1)[1].split('&&', 1)[0].split()

    def test_development_base_has_workload_identity_tools_and_disk_temporary_files(self):
        base = self.dockerfile(Path(__file__).resolve().parents[2] / 'sandbox-guestd/Dockerfile')
        packages = self.packages(base)
        for package in ['git', 'curl', 'ca-certificates', 'openssh-sftp-server']:
            self.assertIn(package, packages)
        self.assertIn('sudo', packages)
        self.assertIn("'sandbox ALL=(ALL:ALL) NOPASSWD: ALL' > /etc/sudoers.d/sandbox", base)
        self.assertIn('chmod 0440 /etc/sudoers.d/sandbox', base)
        self.assertIn('visudo -cf /etc/sudoers.d/sandbox', base)
        self.assertIn('useradd --uid 1000 --create-home --shell /bin/bash sandbox', base)
        self.assertIn('getent passwd 1000', base)
        self.assertIn('USER 1000:1000', base)
        self.assertIn('HOME=/home/sandbox', base)
        self.assertIn('TMPDIR=/var/tmp', base)
        self.assertIn('mkdir -p /run/bruh /workspace /var/tmp', base)
        self.assertIn('chmod 1777 /var/tmp', base)
        self.assertIn('test -x /usr/lib/openssh/sftp-server', base)
        self.assertIn('test -s /etc/ssl/certs/ca-certificates.crt', base)

    def test_dind_derivative_installs_and_checks_its_own_engine_and_firewall_tools(self):
        dind = self.dockerfile(Path(__file__).resolve().parents[1] / 'dind/Dockerfile')
        self.assertIn('ARG BASE_IMAGE=bruh-sandbox:dev', dind)
        self.assertIn('FROM ${BASE_IMAGE}', dind)
        packages = self.packages(dind)
        for package in ['docker.io', 'docker-cli', 'iptables']:
            self.assertIn(package, packages)
        for tool in ['dockerd', 'docker', 'iptables']:
            self.assertRegex(dind, rf'command -v {tool}(?:\s|$)')
        for tool in ['iptables', 'ip6tables']:
            self.assertIn(f'update-alternatives --set {tool} /usr/sbin/{tool}-legacy', dind)
            self.assertIn(f'{tool} --version', dind)
        self.assertIn('DOCKER_HOST=unix:///var/run/docker.sock', dind)
        self.assertFalse(any(line.strip().startswith('VOLUME ') for line in dind.splitlines()))


class BootstrapTests(unittest.TestCase):
    def setUp(self):
        boot.STOP = False

    def test_rejects_unprivileged_or_unmanaged_invocation(self):
        with patch.object(boot.os, 'getuid', return_value=1000):
            with self.assertRaisesRegex(RuntimeError, 'Docker provider'):
                boot.serve()
        with patch.object(boot.os, 'getuid', return_value=0), patch.dict(boot.os.environ, {}, clear=True):
            with self.assertRaisesRegex(RuntimeError, 'Docker provider'):
                boot.serve()

    def test_refuses_host_cgroup_namespace(self):
        with patch.object(Path, 'read_text', return_value='0::/system.slice/docker-other.scope'):
            with self.assertRaisesRegex(RuntimeError, 'private cgroup'):
                boot.prepare_cgroups()

    def test_early_child_failure_is_not_readiness(self):
        child = Mock(pid=123)
        child.poll.return_value = 17
        with self.assertRaisesRegex(RuntimeError, 'exited with 17'):
            boot.wait_until(lambda: True, 1, [child])

    def test_stop_interrupts_readiness(self):
        boot.stop_requested(signal.SIGTERM, None)
        with self.assertRaisesRegex(RuntimeError, 'interrupted'):
            boot.wait_until(lambda: False, 1)

    def test_starts_only_unix_daemon_then_unprivileged_guest_daemon_and_cleans_up(self):
        # The socket the provider's bridge dials (bruh_sandbox_api::GUEST_SOCKET);
        # the test below waits on a temporary one instead.
        self.assertEqual(boot.SOCKET, Path(os.environ.get('BRUH_GUEST_SOCKET', '/run/bruh/guest.sock')))
        for fail_startup in [False, True]:
            boot.STOP = False
            with tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                ready = root / 'state/ready'
                socket = root / 'sandbox/guest.sock'
                daemon, server = Mock(pid=123), Mock(pid=456)
                def wait(_check, _timeout, children):
                    if fail_startup:
                        raise RuntimeError('fake startup failure')
                    if len(children) == 2:
                        boot.STOP = True
                with patch.object(boot, 'READY', ready), patch.object(boot, 'SOCKET', socket), \
                     patch.object(boot.os, 'getuid', return_value=0), \
                     patch.dict(boot.os.environ, {'BRUH_DIND':'1', 'TMPDIR':'/var/tmp'}), \
                     patch.object(boot.os.path, 'ismount', return_value=True), \
                     patch.object(boot.os, 'chown'), patch.object(boot.signal, 'signal'), \
                     patch.object(boot, 'prepare_cgroups'), patch.object(boot, 'wait_until', side_effect=wait), \
                     patch.object(boot.subprocess, 'Popen', side_effect=[daemon, server]) as spawn, \
                     patch.object(boot, 'shutdown') as shutdown:
                    if fail_startup:
                        with self.assertRaisesRegex(RuntimeError, 'fake startup failure'):
                            boot.serve()
                        shutdown.assert_called_once_with([daemon])
                    else:
                        boot.serve()
                        shutdown.assert_called_once_with([daemon, server])
                        self.assertEqual(spawn.call_args_list[1].args[0],
                                         ['/usr/local/bin/bruh-sandbox-guestd', 'serve'])
                        options = spawn.call_args_list[1].kwargs
                        self.assertEqual((options['user'], options['group'], options['extra_groups']), (1000, 1000, []))
                        self.assertEqual(options['env']['DOCKER_HOST'], boot.DOCKER_HOST)
                        self.assertEqual(options['env']['TMPDIR'], '/var/tmp')
                    argv = spawn.call_args_list[0].args[0]
                    self.assertEqual(argv[argv.index('--host') + 1], 'unix:///var/run/docker.sock')
                    self.assertFalse(any('tcp://' in arg for arg in argv))
                    self.assertFalse(ready.exists())

    def test_shutdown_terminates_and_reaps_owned_processes(self):
        child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'], start_new_session=True)
        try:
            boot.shutdown([child])
            self.assertIsNotNone(child.poll())
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()


if __name__ == '__main__':
    unittest.main()
