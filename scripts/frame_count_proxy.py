#!/usr/bin/env python3
"""Tiny relaying proxy that counts DM frames per direction."""
import socket, threading, struct, sys

PROXY_PORT = int(sys.argv[1])          # listen port
LOG = open(sys.argv[2], 'w')           # frame log
counts = {'c2s': 0, 's2c': 0, 'c2s_pkts': 0, 's2c_pkts': 0}

def frames_in(buf):
    """Count complete 64B-header DM frames in a byte string."""
    n = 0; off = 0
    while off + 64 <= len(buf):
        body = struct.unpack_from('<i', buf, off + 6)[0]
        if body < 0 or off + 64 + body > len(buf):
            break
        n += 1
        off += 64 + body
    return n

def pump(src, dst, tag):
    while True:
        data = src.recv(65536)
        if not data: break
        f = frames_in(data)
        if f:
            counts[tag] += f
            counts[tag + '_pkts'] += 1
        dst.sendall(data)
    dst.close(); src.close()

def handle(client):
    server = socket.socket()
    server.connect(('127.0.0.1', 5236))
    t1 = threading.Thread(target=pump, args=(client, server, 'c2s'))
    t2 = threading.Thread(target=pump, args=(server, client, 's2c'))
    t1.start(); t2.start(); t1.join(); t2.join()
    LOG.write(repr(counts) + '\n'); LOG.flush()

srv = socket.socket(); srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(('127.0.0.1', PROXY_PORT)); srv.listen(5)
print('listening', PROXY_PORT, flush=True)
while True:
    c, _ = srv.accept()
    threading.Thread(target=handle, args=(c,)).start()
