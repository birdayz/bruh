# Data-plane adapter for Docker exec stdio. The lease-owned abstract-socket server
# disappearing closes this adapter too, including on controller connection loss.
import os
import socket
import sys
import threading

peer = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
peer.settimeout(None if sys.argv[2] == 'sftp' else 600)
peer.connect('\0' + sys.argv[1])
peer.sendall(b'C')

def upload():
    try:
        while True:
            data = os.read(0, 65536)
            if not data:
                peer.shutdown(socket.SHUT_WR)
                return
            peer.sendall(data)
    except OSError:
        try:
            peer.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass

threading.Thread(target=upload, daemon=True).start()
try:
    while True:
        data = peer.recv(65536)
        if not data:
            break
        remaining = memoryview(data)
        while remaining:
            remaining = remaining[os.write(1, remaining):]
finally:
    peer.close()
