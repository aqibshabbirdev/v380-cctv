#!/usr/bin/env python3
"""V380 camera LAN client for newer ("v32") firmware.
Writes raw H.264/H.265 (Annex-B) elementary stream to stdout.

usage: v380.py <ip> <device_id> [--low] [--probe]
Credentials come from cameras.json next to this file (never from argv):
  { "<device_id>": { "user": "admin", "password": "..." } }
"""
import socket, struct, sys, os, json, secrets, string
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

HERE = os.path.dirname(os.path.abspath(__file__))
STATIC_KEY = b"macrovideo+*#!^@"
MEDIA_TAIL = bytes.fromhex("5c79142c46238161f00d8082")  # 12 bytes after the ticket


def ecb_enc(key, data):
    e = Cipher(algorithms.AES(key), modes.ECB()).encryptor()
    return e.update(data) + e.finalize()


def ecb_dec(key, data):
    d = Cipher(algorithms.AES(key), modes.ECB()).decryptor()
    return d.update(data) + d.finalize()


def pw_blob(password):
    """48-byte: AES(rk, AES(static, pw padded w/ NULs to 48)); prefixed by rk(16)."""
    pw = password.encode()
    if len(pw) > 48:
        pw = pw[:48]
    pw += b"\0" * (48 - len(pw))
    rk = "".join(secrets.choice(string.ascii_letters + string.digits)
                 for _ in range(16)).encode()
    return rk, ecb_enc(rk, ecb_enc(STATIC_KEY, pw))


def recvn(s, n):
    b = b""
    while len(b) < n:
        c = s.recv(n - len(b))
        if not c:
            raise ConnectionError("closed")
        b += c
    return b


def login(ip, dev, user, password):
    s = socket.create_connection((ip, 8800), 5)
    s.settimeout(5)
    p = bytearray(520)
    struct.pack_into("<IIB I", p, 0, 1167, 1022, 31, 1)  # cmd, LAN-direct 1022, ver31, unk=1
    struct.pack_into("<I", p, 13, dev)
    p[49:49 + len(user)] = user.encode()
    rk, blob = pw_blob(password)
    p[81:97] = rk
    p[97:97 + len(blob)] = blob
    s.sendall(p)
    r = recvn(s, 64)
    s.close()
    cmd, res, _val = struct.unpack_from("<iii", r, 0)
    devver = r[12]
    ticket = struct.unpack_from("<I", r, 13)[0]
    return cmd, res, ticket, devver


def stream(ip, dev, ticket, devver, hi, out):
    s = socket.create_connection((ip, 8800), 5)
    s.settimeout(10)
    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    p = bytearray(256)
    struct.pack_into("<IIIHIIII", p, 0, 301, dev, 0, 20, ticket, 0, 0x1001,
                     1 if hi else 0)
    s.sendall(p)
    r = recvn(s, 24)
    cmd, res = struct.unpack_from("<ii", r, 0)
    commver, w, h, maxpack = struct.unpack_from("<HIII", r, 8)
    print(f"stream login cmd={cmd} res={res} {w}x{h} commver={commver} "
          f"maxpack={maxpack} devver={devver}", file=sys.stderr)
    if res not in (402, 1001, 0, -11, -12):
        raise RuntimeError(f"stream login refused res={res}")
    b = bytearray(256)
    struct.pack_into("<IH", b, 0, 303, 0x3001)
    s.sendall(b)
    recvn(s, 8)  # 303 ack (u32 result, u32 pad) before the first fragment

    media_key = struct.pack("<I", ticket) + MEDIA_TAIL
    decrypt = devver > 30 and commver != 21
    vbuf = bytearray()
    started = False
    while True:
        hd = recvn(s, 12)
        if hd[0] != 0x7f:
            if hd[0] in (0x1f, 0x6f):
                continue
            # resync is not implemented; a stray byte restarts the stream
            raise RuntimeError(f"unknown marker {hd[0]:#x}")
        typ = hd[1]
        tot, cur, ln = struct.unpack_from("<HHH", hd, 3)
        if ln == 0 or ln > 20000:
            raise RuntimeError(f"bad frag len {ln}")
        pl = recvn(s, ln)
        is_video = typ in (0x00, 0x01, 0x28, 0x29)
        if not is_video:
            continue  # audio/other handled later
        vbuf += pl
        if cur != tot - 1:
            continue
        frame = bytes(vbuf)
        vbuf.clear()
        if len(frame) <= 16:
            continue
        payload = bytearray(frame[16:])  # drop 16-byte inner header
        if decrypt:
            off = 0
            while off + 64 <= len(payload):
                payload[off:off + 64] = ecb_dec(media_key, bytes(payload[off:off + 64]))
                off += 80
        i = payload.find(b"\x00\x00\x01")
        if i < 0:
            continue
        typ_low = typ in (0x00, 0x28)
        if typ_low:
            started = True
        if started:
            out.write(bytes(payload[i:]))
            out.flush()


if __name__ == "__main__":
    ip, dev = sys.argv[1], int(sys.argv[2])
    cfg = {}
    try:
        cfg = json.load(open(os.path.join(HERE, "cameras.json"))).get(str(dev), {})
    except FileNotFoundError:
        pass
    cmd, res, ticket, devver = login(ip, dev, cfg.get("user", "admin"),
                                     cfg.get("password", ""))
    msg = {1001: "ok", 1011: "invalid username", 1012: "invalid password",
           1018: "invalid device id"}.get(res, "?")
    print(f"login cmd={cmd} result={res} ({msg}) devver={devver} "
          f"ticket={ticket}", file=sys.stderr)
    if "--probe" in sys.argv or res != 1001:
        sys.exit(0 if res == 1001 else 2)
    stream(ip, dev, ticket, devver, "--low" not in sys.argv, sys.stdout.buffer)
