"""Loopback TLS fixture for Rust acquisition tests; generates disposable keys.

Uses Python's TLS server and the OpenSSL already supplied by macOS.
No certificate, key or trust override is shipped in the application.
"""
import errno
import http.server
import json
import os
from pathlib import Path
import re
import shutil
import ssl
import socketserver
import subprocess
import threading
import sys
import time


class LoopbackServer(http.server.ThreadingHTTPServer):
    def server_bind(self):
        # HTTPServer.server_bind calls socket.getfqdn(), which can wait for
        # reverse-DNS timeouts even for 127.0.0.1 on hosted macOS runners.
        # This fixture only needs the numeric bound port, never a DNS name.
        socketserver.TCPServer.server_bind(self)
        self.server_name = 'localhost'
        self.server_port = self.socket.getsockname()[1]


def main():
    started = time.monotonic()
    root = Path(sys.argv[1])
    openssl = shutil.which('openssl')
    gate = (Path(__file__).resolve().parents[1] / 'crates/vz-core/src/cloud_gate.rs').read_text()
    # Use the same hostnames that the Rust transport resolves to loopback in tests.
    allowed = re.search(r'pub const ALLOWED: \[&str; \d+\] = (\[.*?\]);', gate, re.DOTALL)
    if not allowed:
        raise ValueError('Missing provider allowlist in cloud_gate.rs')
    provider_names = ','.join('DNS:' + host for host in json.loads(allowed.group(1)))
    config = root / 'openssl.cnf'
    config.write_text('[req]\ndistinguished_name=dn\nx509_extensions=ext\nprompt=no\n'
                      f'[dn]\nCN=localhost\n[ext]\nsubjectAltName=DNS:localhost,{provider_names},IP:127.0.0.1\n'
                      'basicConstraints=critical,CA:TRUE\nkeyUsage=digitalSignature,keyEncipherment,keyCertSign\nextendedKeyUsage=serverAuth\n')
    rtk = ['rtk', 'proxy'] if shutil.which('rtk') else []
    subprocess.run([*rtk, openssl, 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
                    '-config', str(config), '-keyout', str(root / 'key.pem'),
                    '-out', str(root / 'cert.pem')], check=True, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL)
    print(f'TLS fixture certificate ready in {time.monotonic() - started:.3f}s', file=sys.stderr, flush=True)
    plan = json.loads((root / 'plan.json').read_text())
    requests = []
    request_lock = threading.Lock()

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            self.do_GET()

        def do_GET(self):
            body_in = self.rfile.read(int(self.headers.get('Content-Length', 0)))
            with request_lock:
                index = len(requests)
                requests.append({'method': self.command, 'host': self.headers.get('Host'),
                                 'path': self.path, 'range': self.headers.get('Range'),
                                 'body_size': len(body_in), 'body': body_in.decode('utf-8'),
                                 'headers': {key: value for key, value in self.headers.items()
                                             if key.lower() not in ('authorization', 'x-api-key')}})
                (root / 'requests.json').write_text(json.dumps(requests))
            action = plan[min(index, len(plan) - 1)]
            if action.get('lifecycle'):
                # Keys are inspected for fake rejection but never recorded.
                rejected = (self.headers.get('x-api-key') or self.headers.get('Authorization', '')).endswith('reject')
                if self.path.endswith('/models'):
                    action = {'status': 401 if rejected else 200, 'body': '{}'}
                else:
                    first = 'data: ' + json.dumps({'type': 'content_block_delta', 'delta': {'type': 'text_delta', 'text': 'Thirty days [1].'}}) + '\n\n'
                    end = 'data: ' + json.dumps({'type': 'message_delta', 'delta': {'stop_reason': 'end_turn'}}) + '\n\ndata: {"type":"message_stop"}\n\n'
                    if self.path.endswith('/responses'):
                        first = 'data: ' + json.dumps({'type': 'response.output_text.delta', 'delta': 'Thirty days [1].'}) + '\n\n'
                        end = 'data: {"type":"response.completed"}\n\n'
                    self.send_response(200)
                    self.send_header('Content-Type', 'text/event-stream')
                    # The peer must close this unbounded HTTP/1.0 response.
                    self.end_headers()
                    self.wfile.write(first.encode())
                    self.wfile.flush()
                    if (root / 'stall').exists():
                        (root / 'streaming').touch()
                        self.connection.settimeout(5)
                        try:
                            closed = self.connection.recv(1) == b''
                        except (ConnectionError, ssl.SSLError):
                            closed = True
                        except TimeoutError:
                            closed = False
                        if closed:
                            (root / 'closed').touch()
                        return
                    self.wfile.write(end.encode())
                    self.wfile.flush()
                    self.connection.settimeout(5)
                    try:
                        closed = self.connection.recv(1) == b''
                    except (ConnectionError, ssl.SSLError):
                        closed = True
                    except TimeoutError:
                        closed = False
                    if closed:
                        (root / 'closed').touch()
                    return
            time.sleep(action.get('header_delay', 0))
            try:
                self.send_response(action.get('status', 200))
                for key, value in action.get('headers', {}).items():
                    self.send_header(key, value.replace('{port}', str(self.server.server_port)))
                body = action['body'].encode() if 'body' in action else action.get('byte', 'x').encode() * action.get('length', 100)
                self.send_header('Content-Length', str(action.get('declared_length', len(body))))
                self.end_headers()
                prefix = action.get('prefix', 0)
                if prefix:
                    self.wfile.write(body[:prefix])
                    self.wfile.flush()
                time.sleep(action.get('body_delay', 0))
                self.wfile.write(body[prefix:])
            except (BrokenPipeError, ConnectionError, ssl.SSLError):
                pass

    # Assigned bridge jobs must keep disposable listeners within their range.
    base = int(os.environ.get('KD_BRIDGE_PORT_BASE', '0'))
    count = int(os.environ.get('KD_BRIDGE_PORT_COUNT', '1')) if base else 1
    for port in range(base, base + count):
        try:
            server = LoopbackServer(('127.0.0.1', port), Handler)
            break
        except OSError as error:
            if error.errno != errno.EADDRINUSE or port == base + count - 1:
                raise
    else:
        raise RuntimeError('empty TLS fixture port range')
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(root / 'cert.pem', root / 'key.pem')
    server.socket = context.wrap_socket(server.socket, server_side=True)
    print(f'TLS fixture listener ready in {time.monotonic() - started:.3f}s', file=sys.stderr, flush=True)
    print(server.server_port, flush=True)
    server.serve_forever()


if __name__ == '__main__':
    main()
