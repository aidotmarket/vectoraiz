"""Double-launch the real desktop, including with the first window minimized."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def wait_report(path, child):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        assert child.poll() is None, 'First instance exited unexpectedly'
        if path.is_file():
            try:
                return json.loads(path.read_text())
            except json.JSONDecodeError:
                pass  # The writer may still be completing the report.
        time.sleep(0.1)
    raise AssertionError(f'No complete window report: {path}')


def test(binary, cwd=None, env=None, result_path=None):
    results = []
    for minimized in (False, True):
        with tempfile.TemporaryDirectory(prefix='vz-single-instance-') as temporary:
            root = Path(temporary)
            ready, report = root / 'ready.json', root / 'focus.json'
            settings = dict(env or os.environ, VZ_SINGLE_INSTANCE_READY=str(ready),
                            VZ_SINGLE_INSTANCE_REPORT=str(report))
            if minimized:
                settings['VZ_SINGLE_INSTANCE_MINIMIZE'] = '1'
            first = subprocess.Popen([str(binary), '--single-instance-test'], cwd=cwd, env=settings)
            try:
                initial = wait_report(ready, first)
                assert initial['pid'] == first.pid and initial['minimized'] == minimized, initial
                second = subprocess.Popen([str(binary), '--single-instance-test'], cwd=cwd, env=settings)
                try:
                    assert second.wait(timeout=20) == 0, 'Second launch did not exit'
                finally:
                    if second.poll() is None:
                        second.kill()
                        second.wait(timeout=10)
                focused = wait_report(report, first)
                result = {'initial': initial, 'focused': focused, 'second_exit': second.returncode,
                          'original_alive': first.poll() is None, 'desktop_before': {'focus_required': True},
                          'desktop_after': {'focus_required': True}, 'handoff': None,
                          'real_focus': 'VERIFIED' if focused['focused'] else 'UNVERIFIED'}
                results.append(result)
                if result_path:
                    Path(result_path).write_text(json.dumps(results, indent=2))
                print(json.dumps(result), flush=True)
                assert focused['pid'] == first.pid and focused['minimized'] is False, focused
                assert focused['visible'] is True, focused
                assert focused['focus_requested'] is True and focused['focus_request_accepted'] is True, focused
                assert first.poll() is None, 'Original process must remain alive'
                assert focused['focused'] is True, focused
                print(f'PASS: second exit 0, original pid {first.pid} alive, visible, restored, focus requested; '
                      f"real focus {result['real_focus']}; initially minimized={minimized}", flush=True)
            finally:
                first.terminate()
                try:
                    first.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    first.kill()
                    first.wait(timeout=10)

    return results


if __name__ == '__main__':
    test(Path(sys.argv[1]).resolve())
