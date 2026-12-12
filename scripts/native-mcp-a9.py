#!/usr/bin/env python3
"""Installed-app A9: continuous capture, proven attribution, zero loss, no fallback."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import ipaddress
from datetime import datetime, timezone
import socket
import subprocess
import time

ROOT = Path(__file__).resolve().parents[1]
PRE_MESSAGE = b'M3 pre-capture control send'
NEGATIVE_MESSAGE = b'M3 asynchronous negative control'


def utc_now():
    return datetime.now(timezone.utc).isoformat()


def ip(value):
    address = ipaddress.ip_address(value)
    return str(address.ipv4_mapped if isinstance(address, ipaddress.IPv6Address) and address.ipv4_mapped else address)


def run(argv, evidence, timeout=30, accepted=(0,)):
    result = subprocess.run(list(map(str, argv)), capture_output=True, text=True, timeout=timeout)
    evidence.write(subprocess.list2cmdline(list(map(str, argv))) + '\n' + result.stdout + result.stderr + '\n'); evidence.flush()
    if result.returncode not in accepted:
        raise RuntimeError(f'STOP: approved A9 command failed ({result.returncode}): {argv[0]}; see a9-commands.log')
    return result.stdout


def wait(path, timeout=150):
    deadline = time.monotonic() + timeout
    while not path.exists():
        if time.monotonic() > deadline:
            raise TimeoutError(f'A9 marker missing: {path.name}')
        time.sleep(.05)


def enumerate_sockets(pids, addresses, evidence):
    resolved = {ip(address) for values in addresses.values() for address in values}
    for pid in pids:
        output = run(['lsof','-nP','-i','-a','-p',pid], evidence, accepted=(0,1))
        for line in output.splitlines()[1:]:
            assert ' UDP ' not in line, f'UDP endpoint owned by pid {pid}'
            assert '(LISTEN)' not in line, f'TCP listener owned by pid {pid}'
            if '(ESTABLISHED)' in line:
                remote = line.split('->', 1)[1].split()[0].rsplit(':', 1)[0].strip('[]')
                assert ip(remote) not in resolved, f'Established ai.market connection owned by pid {pid}'
    return []


def check_macos(packets, app_pid, bridge_pids, port, pre_port, negative_port, window, evidence):
    app = []; bridge = []
    for line in packets.splitlines():
        if not window[0] <= float(line.split()[0]) <= window[1]: continue
        if re.search(r'vectoraiz[:.\s]' + str(app_pid) + r'\b', line, re.I): app.append(line)
        if any(re.search(r'vectoraiz-mcp[:.\s]' + str(pid) + r'\b', line, re.I) for pid in bridge_pids): bridge.append(line)
    evidence.write('In-window app packets:\n' + '\n'.join(app) + '\nIn-window bridge packets:\n' + '\n'.join(bridge) + '\n'); evidence.flush()
    def direction(line):
        token = re.search(r'\(proc ([^:(),]+):(\d+), (in|out)\)', line)
        assert token and token[1].lower() == 'vectoraiz' and int(token[2]) == app_pid, 'STOP: unrecognised pktap process/direction token'
        return token[3]
    for line in app:
        direction(line)
    def outgoing(line, source_port):
        return direction(line) == 'out' and re.search(r'127\.0\.0\.1\.' + str(source_port) + r' > 127\.0\.0\.1\.' + str(port) + r':', line)
    assert any(outgoing(line, pre_port) and f'length {len(PRE_MESSAGE)}' in line for line in app), 'STOP: pre-capture send not attributed to app PID'
    assert any(outgoing(line, negative_port) and 'Flags [S]' in line for line in app), 'Negative connection missing'
    assert any(outgoing(line, negative_port) and f'length {len(NEGATIVE_MESSAGE)}' in line for line in app), 'Asynchronous negative send missing'
    for line in app:
        # pktap may attribute received packets to the app as well. Only the two
        # exact loopback tuples are controls, in either direction.
        allowed = any(outgoing(line, source_port) or re.search(
            r'127\.0\.0\.1\.' + str(port) + r' > 127\.0\.0\.1\.' + str(source_port) + r':', line)
            for source_port in [pre_port, negative_port])
        assert allowed or direction(line) == 'in', 'App made a network connection or sent during tools'
    assert not bridge, 'Bridge made a network connection'


def main():
    parser=argparse.ArgumentParser();parser.add_argument('--bridge',type=Path,required=True);parser.add_argument('--control',type=Path,required=True)
    args=parser.parse_args();control=args.control
    spec = importlib.util.spec_from_file_location('mcp_protocol', ROOT / 'scripts/native-mcp-protocol.py')
    protocol = importlib.util.module_from_spec(spec); spec.loader.exec_module(protocol)
    wait(control/'ready.json',1000);ready=json.loads((control/'ready.json').read_text())
    # DNS is outside the capture/tool window and never runs in either product process.
    addresses={host:sorted({r[4][0] for r in socket.getaddrinfo(host,443)}) for host in ['ai.market','api.ai.market']}
    Path('a9-resolved.json').write_text(json.dumps(addresses,indent=2))
    listener=socket.socket();listener.bind(('127.0.0.1',0));listener.listen(2);listener.settimeout(30)
    port=listener.getsockname()[1]
    (control/'target.tmp').write_text(f'127.0.0.1:{port}')
    (control/'target.tmp').replace(control/'target')
    # Accept first, before starting tcpdump so this socket predates capture.
    pre_connection, pre_address = listener.accept()
    wait(control/'pre.connected',30)
    assert (control/'pre.connected').read_text().strip() == f'{pre_address[0]}:{pre_address[1]}'
    pre_connection.settimeout(5)
    negative_address = None
    window = [None, None]
    snapshots = []
    capture_path = Path('a9.pcapng').resolve()
    pid_path = Path('a9-tcpdump.pid').resolve()
    assert capture_path.parent == Path.cwd().resolve() and pid_path.parent == Path.cwd().resolve()
    tcpdump_pid = None
    bridges=[];bridge_pids=[];capture=None
    with Path('a9-commands.log').open('w',encoding='utf-8') as evidence, Path('a9-tcpdump.log').open('w',encoding='utf-8') as capture_log:
        evidence.write(f'Pre-capture accepted tuple {pre_address} -> 127.0.0.1:{port} at {utc_now()}\n'); evidence.flush()
        try:
            snapshots += enumerate_sockets([ready['pid']], addresses, evidence)
            channel = Path.home() / 'Library/Application Support/vectorAIz/mcp.sock'
            assert channel.parent.stat().st_mode & 0o777 == 0o700, 'Installed channel directory is not 0700'
            assert channel.stat().st_mode & 0o777 == 0o600, 'Installed socket is not 0600'
            nobody = run(['sudo', '-n', '-u', 'nobody', '/usr/bin/id', '-u'], evidence)
            assert int(nobody.strip()) != os.getuid(), 'Directory probe did not change uid'
            run(['sudo', '-n', '-u', 'nobody', '/bin/test', '-x', channel.parent], evidence, accepted=(1,))
            evidence.write('Channel security PASS: other uid cannot traverse the installed 0700 directory\n'); evidence.flush()
            pid_path.unlink(missing_ok=True)
            command=['sudo','-n','sh','-c','echo $$ > "$1" || exit 1; exec tcpdump -i pktap,all -k NP -w "$2"','sh',str(pid_path),str(capture_path)]
            evidence.write(subprocess.list2cmdline(command) + '\n'); evidence.flush()
            capture=subprocess.Popen(command,stdout=capture_log,stderr=subprocess.STDOUT)
            wait(pid_path,5)
            tcpdump_pid=int(pid_path.read_text().strip())
            assert tcpdump_pid > 1, 'STOP: invalid tcpdump PID file'
            evidence.write(f'Read tcpdump PID {tcpdump_pid} before capture.started\n'); evidence.flush()
            time.sleep(.5)
            assert capture.poll() is None, 'STOP: approved tcpdump command failed; see a9-tcpdump.log'
            window[0] = time.time()
            Path('a9-window.json').write_text(json.dumps({'start': window[0], 'start_utc': utc_now()}))
            (control/'capture.started').touch()
            negative_connection, negative_address = listener.accept()
            with negative_connection:
                negative_connection.settimeout(5)
                assert negative_connection.recv(1024) == NEGATIVE_MESSAGE, 'Negative control did not reach test address'
            wait(control/'negative.done',30)
            client_file = control/'a9.client'
            client_file.write_text(ready['client'])
            for era, file_mode in [('modern',False),('legacy',False),('modern',True)]:
                bridge=protocol.Client(args.bridge,ready['client'],era,evidence,client_file=client_file if file_mode else None);bridges.append(bridge);bridge_pids.append(bridge.child.pid)
                bridge.startup();bridge.tools_run(True)
            snapshots += enumerate_sockets([ready['pid'],*bridge_pids],addresses,evidence)
            (control/'granted.done').touch();wait(control/'removed',30)
            for bridge in bridges: bridge.tools_run(False)  # Same open stdio process after revocation.
            snapshots += enumerate_sockets([ready['pid'],*bridge_pids],addresses,evidence)
        finally:
            window[1] = time.time()
            Path('a9-window.json').write_text(json.dumps({'start': window[0], 'end': window[1], 'start_utc': datetime.fromtimestamp(window[0], timezone.utc).isoformat() if window[0] else None, 'end_utc': utc_now()}, indent=2))
            Path('a9-sockets.json').write_text(json.dumps(snapshots, indent=2))
            (control/'capture.finished').touch()
            for bridge in bridges: bridge.close()
            listener.close()
            if capture is not None:
                processes=subprocess.run(['ps','-axo','pid,ppid,user,command'],capture_output=True,text=True,check=True).stdout
                evidence.write('ps -axo pid,ppid,user,command (sudo/tcpdump):\n' + '\n'.join(line for line in processes.splitlines() if re.search(r'\b(sudo|tcpdump)\b',line)) + '\n')
                sudo_version=subprocess.run(['sudo','-V'],capture_output=True,text=True,check=True).stdout
                evidence.write('sudo -V | head -1: ' + sudo_version.splitlines()[0] + '\n'); evidence.flush()
                assert tcpdump_pid is not None, 'STOP: tcpdump PID file was not readable'
                run(['sudo','-n','kill','-INT',tcpdump_pid],evidence)
                assert capture.wait(timeout=15)==0, 'tcpdump failed'
                capture_log.flush()
                losses=re.findall(r'(\d+) packets dropped by kernel',Path('a9-tcpdump.log').read_text())
                assert losses and all(int(n)==0 for n in losses), 'STOP: packet loss or absent tcpdump loss statistic'
        packets=run(['tcpdump','-r',capture_path,'-k','NPD','-nn','-tt'],evidence)
        Path('a9-packets.txt').write_text(packets)
        check_macos(packets,ready['pid'],bridge_pids,port,pre_address[1],negative_address[1],window,evidence)
        with pre_connection:
            assert pre_connection.recv(1024) == PRE_MESSAGE, 'STOP: pre-capture write did not reach accepted control socket'
        (control/'done').touch()
        evidence.write('A9 PASS: zero loss, both controls attributed, granted + removed, both eras, no non-control connection created or sent in window\n')
    print('A9 continuous capture PASS',flush=True)


if __name__=='__main__':
    try:
        main()
    except Exception as error:
        Path('a9-result.json').write_text(json.dumps({'status': 'STOPPED', 'reason': str(error)}, indent=2))
        raise
    Path('a9-result.json').write_text(json.dumps({'status': 'PASS'}))
