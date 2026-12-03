# Call-owned sandbox process, launched as one GuestService Run. Cancelling the call
# or losing its connection kills this process and all of its sockets. Linux abstract sockets
# disappear with the process; no pidfiles, socket files or background daemons.
import os
import subprocess
import socket
import sys
import threading
import time


def connect_loopback(port):
    deadline = time.monotonic() + 10
    for family, host in [(socket.AF_INET, '127.0.0.1'), (socket.AF_INET6, '::1')]:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError('loopback connection timed out')
        remote = socket.socket(family, socket.SOCK_STREAM)
        try:
            remote.settimeout(remaining)
            remote.connect((host, port))
            return remote
        except OSError:
            remote.close()
            if family == socket.AF_INET6:
                raise

def copy(source, destination):
    try:
        while True:
            data = source.recv(65536)
            if not data:
                destination.shutdown(socket.SHUT_WR)
                return
            destination.sendall(data)
    except OSError:
        try:
            destination.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass

def connection(local):
    try:
        local.settimeout(600)
        # Readiness probes connect and close without opening a target TCP socket.
        if local.recv(1) != b'C':
            return
        if mode == 'sftp':
            local.settimeout(None)
            args = ['/usr/lib/openssh/sftp-server', '-d', '/workspace']
            if value == 'ro':
                args.append('-R')
            subprocess.run(args, stdin=local, stdout=local, check=True)
            return
        with connect_loopback(int(value)) as remote:
            remote.settimeout(600)
            upload = threading.Thread(target=copy, args=(local, remote), daemon=True)
            upload.start()
            copy(remote, local)
    except (OSError, subprocess.SubprocessError) as error:
        print('access broker:', error, file=sys.stderr, flush=True)
    finally:
        try:
            local.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        local.close()
        slots.release()

def main():
    global mode, value, slots
    name, mode, value = sys.argv[1:]
    if mode == 'sftp' and not os.access('/usr/lib/openssh/sftp-server', os.X_OK):
        raise RuntimeError('OpenSSH SFTP server is not installed in this sandbox')
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server.bind('\0' + name)
    server.listen(32)
    slots = threading.BoundedSemaphore(32)
    while True:
        local, _ = server.accept()
        if not slots.acquire(blocking=False):
            local.close()
            continue
        threading.Thread(target=connection, args=(local,), daemon=True).start()


if __name__ == '__main__':
    main()
