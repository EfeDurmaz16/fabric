"""Multiplex one fixed loopback service over a raw Daytona PTY."""
import base64
import socket
import struct
import sys
import threading


def bridge(port, server):
    lock = threading.Lock()
    peers = {}

    def send(key, data):
        with lock:
            frame = struct.pack("!I", key) + data
            sys.stdout.buffer.write(b"HD:" + base64.b64encode(frame) + b"\n")
            sys.stdout.buffer.flush()

    def copy(key, sock):
        try:
            while True:
                chunk = sock.recv(16384)
                if not chunk:
                    break
                send(key, chunk)
        except OSError:
            pass
        finally:
            send(key, b"")

    def wire(key, sock):
        peers[key] = sock
        threading.Thread(target=copy, args=(key, sock), daemon=True).start()

    def listening():
        with socket.socket() as listener:
            listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            listener.bind(("127.0.0.1", port))
            listener.listen(32)
            print("READY", flush=True)
            key = 0
            while True:
                sock, _ = listener.accept()
                key += 1
                wire(key, sock)

    if server:
        threading.Thread(target=listening, daemon=True).start()
    while True:
        row = sys.stdin.buffer.readline(32768)
        if not row:
            return
        if not row.startswith(b"HD:") or not row.endswith(b"\n"):
            raise ValueError("bad frame")
        packet = base64.b64decode(row[3:-1], validate=True)
        key, = struct.unpack("!I", packet[:4])
        data = packet[4:]
        if not data:
            old = peers.pop(key, None)
            if old:
                try:
                    old.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                old.close()
            continue
        if key not in peers:
            if server:
                continue
            if isinstance(port, str):
                sock = socket.socket(socket.AF_UNIX)
                sock.connect(port)
            else:
                sock = socket.create_connection(("127.0.0.1", port))
            wire(key, sock)
        try:
            peers[key].sendall(data)
        except OSError:
            pass


if __name__ == "__main__":
    bridge(sys.argv[1] if sys.argv[2] == "unix" else int(sys.argv[1]), sys.argv[2] == "listen")
