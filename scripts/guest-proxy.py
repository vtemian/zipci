import select
import socket
import socketserver
import sys
from http.server import BaseHTTPRequestHandler


class Proxy(BaseHTTPRequestHandler):
    def do_CONNECT(self):
        if self.path != sys.argv[1] + ":443":
            self.send_error(403)
            return
        with socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM) as remote:
            remote.settimeout(15)
            remote.connect((2, 8443))
            self.send_response(200)
            self.end_headers()
            pair = [remote, self.connection]
            while readable := select.select(pair, [], [], 20)[0]:
                for source in readable:
                    block = source.recv(65536)
                    if not block:
                        return
                    pair[1 - pair.index(source)].sendall(block)


with socketserver.ThreadingTCPServer(("127.0.0.1", 18080), Proxy) as server:
    open("/tmp/proxy-ready", "w").close()
    server.serve_forever()
