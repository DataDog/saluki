"""Exits 0 only when a TCP connection to 127.0.0.1:<port> is refused.

The control port must accept a connection first, and the script retries for a while: it may belong to a process that is
still starting. That shows that connections inside this container work, so that a refusal of the first port is not the
result of a network that is down.

Usage: refused.py <port that must be refused> <port that must accept>
"""

import socket
import sys
import time

CONTROL_WAIT_SECONDS = 20


def connect(port):
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.settimeout(5)
    try:
        sock.connect(("127.0.0.1", port))
    finally:
        sock.close()


def main():
    closed, control = int(sys.argv[1]), int(sys.argv[2])
    deadline = time.time() + CONTROL_WAIT_SECONDS
    while True:
        try:
            connect(control)
            break
        except OSError as error:
            if time.time() > deadline:
                print("control port %d: %r" % (control, error))
                return 3
            time.sleep(1)
    try:
        connect(closed)
    except ConnectionRefusedError:
        print("port %d refused the connection, and control port %d accepted one" % (closed, control))
        return 0
    except OSError as error:
        # A timeout or an unreachable host is not a refusal: nothing shows that no process owns the port.
        print("port %d: %r is not a refusal" % (closed, error))
        return 2
    print("port %d accepted the connection" % closed)
    return 1


sys.exit(main())
