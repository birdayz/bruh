#!/usr/bin/python3
"""Image-owned DinD bootstrap, not part of the generic guest daemon or agent execution."""
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

READY = Path('/run/bruh-dind/ready')
SOCKET = Path('/run/bruh/guest.sock')
CGROUP = Path('/sys/fs/cgroup')
DOCKER_HOST = 'unix:///var/run/docker.sock'
STOP = False


def stop_requested(_signal, _frame):
    global STOP
    STOP = True


def prepare_cgroups():
    # Never rearrange the host's cgroup hierarchy. The provider explicitly uses
    # --cgroupns=private; at boot our own namespace root must be 0::/.
    if Path('/proc/self/cgroup').read_text().strip() != '0::/':
        raise RuntimeError('DinD requires a private cgroup-v2 namespace')
    controllers = (CGROUP / 'cgroup.controllers').read_text().split()
    init = CGROUP / 'init'
    init.mkdir(exist_ok=True)
    for pid in (CGROUP / 'cgroup.procs').read_text().split():
        try:
            (init / 'cgroup.procs').write_text(pid)
        except ProcessLookupError:
            pass  # An exiting process is already out of the namespace root.
    (CGROUP / 'cgroup.subtree_control').write_text(' '.join('+' + c for c in controllers))


def docker_ready():
    try:
        return subprocess.run(['docker', '--host', DOCKER_HOST, 'info'],
                              stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL, timeout=2).returncode == 0
    except subprocess.TimeoutExpired:
        return False


def wait_until(check, seconds, children=()):
    deadline = time.monotonic() + seconds
    while not STOP and time.monotonic() < deadline:
        for child in children:
            code = child.poll()
            if code is not None:
                raise RuntimeError(f'infrastructure process {child.pid} exited with {code}')
        if check():
            return
        time.sleep(0.1)
    raise RuntimeError('DinD startup interrupted or timed out')


def shutdown(children):
    # Signal both immediately. A failing daemon must not leave the guest daemon
    # accepting work, and a stopped guest daemon must not leave an unsupervised
    # Docker daemon.
    for child in children:
        try:
            os.killpg(child.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
    deadline = time.monotonic() + 10
    for child in children:
        try:
            child.wait(timeout=max(0.01, deadline - time.monotonic()))
        except subprocess.TimeoutExpired:
            pass
    for child in children:
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        child.wait()


def serve():
    if os.getuid() != 0 or os.environ.get('BRUH_DIND') != '1':
        raise RuntimeError('use the Docker provider with dind: true and privileged: true')
    if not os.path.ismount('/var/lib/docker') or not os.path.ismount('/run'):
        raise RuntimeError('provider-owned Docker data volume and private /run tmpfs required')
    signal.signal(signal.SIGTERM, stop_requested)
    signal.signal(signal.SIGINT, stop_requested)
    READY.parent.mkdir(mode=0o755, exist_ok=True)
    READY.unlink(missing_ok=True)
    SOCKET.parent.mkdir(mode=0o700, exist_ok=True)
    os.chown(SOCKET.parent, 1000, 1000)
    prepare_cgroups()
    children = []
    try:
        daemon = subprocess.Popen([
            'dockerd', '--host', DOCKER_HOST, '--group', 'sandbox',
            '--data-root', '/var/lib/docker', '--exec-root', '/run/bruh-docker',
            '--pidfile', '/run/bruh-dind/docker.pid',
        ], stdin=subprocess.DEVNULL, stdout=sys.stderr, start_new_session=True)
        children.append(daemon)
        wait_until(docker_ready, 60, children)
        env = dict(os.environ, HOME='/home/sandbox', USER='sandbox', LOGNAME='sandbox',
                   DOCKER_HOST=DOCKER_HOST)
        server = subprocess.Popen(['/usr/local/bin/bruh-sandbox-guestd', 'serve'],
                                  stdin=subprocess.DEVNULL, stdout=sys.stderr,
                                  user=1000, group=1000, extra_groups=[], env=env,
                                  start_new_session=True)
        children.append(server)
        wait_until(SOCKET.exists, 5, children)
        READY.write_text('ready\n')
        while not STOP:
            for child in children:
                code = child.poll()
                if code is not None:
                    raise RuntimeError(f'infrastructure process {child.pid} exited with {code}')
            time.sleep(0.1)
    finally:
        READY.unlink(missing_ok=True)
        shutdown(children)


def main():
    if sys.argv[1:] == ['serve']:
        serve()
    elif sys.argv[1:] == ['wait']:
        wait_until(lambda: READY.exists() and SOCKET.exists(), 90)
    else:
        raise RuntimeError('usage: bruh-dind serve|wait')


if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        print(f'bruh-dind: {error}', file=sys.stderr)
        sys.exit(1)
