"""One HTTP/2 PING round trip to a TLS receiver, at one TLS version.

usage: h2ping.py <port> <1.2|1.3> [client certificate and key file]

The client offers only that TLS version and ALPN `h2`, and verifies the server certificate against `server.pem`. It then
sends the HTTP/2 preface, an empty SETTINGS frame and a PING with a random nonce. The probe passes when the server
answers with a PING acknowledgement that echoes the nonce. The ack shows that the server read bytes that came after the
handshake. TLS 1.3 lets a client finish its handshake before the server has accepted the client certificate, so a
handshake alone proves nothing.

Run it with the Python of the Agent, which has the `ssl` module. The exit code is 0 on a pass.
"""
import os
import socket
import ssl
import struct
import sys

PEM = os.environ.get("PEM", "/tmp/otlp-tls")
TIMEOUT = 5
PING, SETTINGS, GOAWAY = 6, 4, 7
ACK = 1


def frame(kind, flags, payload):
    return struct.pack(">I", len(payload))[1:] + struct.pack(">BBI", kind, flags, 0) + payload


def read_exactly(sock, size):
    data = b""
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        if not chunk:
            raise EOFError("the server closed the connection")
        data += chunk
    return data


def client_context(version):
    """The client context. It never offers a version below TLS 1.2, and it offers only `version`."""
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    # The floor is a constant that holds for every `version`.
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    if version == "1.2":
        context.maximum_version = ssl.TLSVersion.TLSv1_2
    elif version == "1.3":
        context.minimum_version = ssl.TLSVersion.TLSv1_3
        context.maximum_version = ssl.TLSVersion.TLSv1_3
    else:
        raise SystemExit("the TLS version is 1.2 or 1.3, not %r" % version)
    context.load_verify_locations(os.path.join(PEM, "server.pem"))
    context.set_alpn_protocols(["h2"])
    return context


def main():
    port, version = int(sys.argv[1]), sys.argv[2]
    context = client_context(version)
    if len(sys.argv) > 3:
        context.load_cert_chain(sys.argv[3])
    nonce = os.urandom(8)
    with socket.create_connection(("127.0.0.1", port), timeout=TIMEOUT) as raw:
        with context.wrap_socket(raw, server_hostname="localhost") as tls:
            if tls.selected_alpn_protocol() != "h2":
                raise SystemExit("ALPN is %r, not h2" % tls.selected_alpn_protocol())
            tls.sendall(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n" + frame(SETTINGS, 0, b"") + frame(PING, 0, nonce))
            while True:
                header = read_exactly(tls, 9)
                length = int.from_bytes(header[:3], "big")
                kind, flags = header[3], header[4]
                payload = read_exactly(tls, length)
                if kind == GOAWAY:
                    raise SystemExit("the server sent GOAWAY: %r" % payload)
                if kind == SETTINGS and not flags & ACK:
                    tls.sendall(frame(SETTINGS, ACK, b""))
                if kind == PING and flags & ACK:
                    if payload != nonce:
                        raise SystemExit("the PING ack holds %r, not %r" % (payload, nonce))
                    print("PING ack at %s, ALPN h2" % tls.version())
                    return


if __name__ == "__main__":
    try:
        main()
    except (OSError, EOFError, ssl.SSLError) as error:
        sys.exit("no PING ack: %s: %s" % (type(error).__name__, error))
