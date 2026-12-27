"""Linux native Release benchmark, using a private KWin and a synthetic loopback account."""

import argparse
import json
import os
import re
import stat
import statistics
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit


class TalkHandler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        url = urlsplit(self.path)
        query = parse_qs(url.query)
        data = []
        if url.path.endswith('/capabilities'):
            data = {'capabilities': {'spreed': {'features': ['conversation-v4']}}}
        elif url.path.endswith('/room'):
            data = [{'type': 2, 'id': 5, 'token': 'qa', 'displayName': 'Performance fixture',
                     'participantType': 1, 'unreadMessages': 3, 'lastReadMessage': 1, 'isSensitive': False}]
        elif url.path.endswith('/chat/qa'):
            if query.get('lookIntoFuture') == ['1']:
                # The native presenter polls only after applying history to the model.
                if query.get('lastKnownMessageId') == [str(self.server.rows)]:
                    if not self.server.ready.is_set():
                        self.server.poll_time = time.monotonic()
                        self.server.ready.set()
                return self.server.finished.wait(30)
            if self.server.history_time is None:
                self.server.history_time = time.monotonic()
            # Deliberately exceed a normal page to isolate large-history rendering costs.
            data = [{'id': i, 'token': 'qa', 'actorType': 'users',
                     'actorId': 'alice' if i % 3 else 'bob',
                     'actorDisplayName': 'Alice' if i % 3 else 'Bob',
                     'timestamp': 1750000000 + 15 * i,
                     'message': f'A representative text message with some more words for measuring display costs. {i}'}
                    for i in range(1, self.server.rows + 1)]
        payload = json.dumps({'ocs': {'meta': {'status': 'ok', 'statuscode': 200}, 'data': data}}).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


def private_config():
    env = os.environ
    root = Path(env.get('SMOKE_ROOT', ''))
    if not re.fullmatch(r'/tmp/talk-private-bus\.[a-zA-Z0-9]{8}', str(root)):
        raise RuntimeError('Not a private benchmark directory')
    run = root / 'run'
    display = env.get('WAYLAND_DISPLAY', '')
    if (env.get('DISPLAY') or not re.fullmatch(r'native-preview-\d+', display)
            or env.get('HOME') != str(root / 'home') or env.get('XDG_CONFIG_HOME') != str(root / 'config')
            or env.get('XDG_RUNTIME_DIR') != str(run)
            or env.get('DBUS_SYSTEM_BUS_ADDRESS') != f'unix:path={run}/no-system-bus'
            or not re.fullmatch(re.escape(f'unix:path={run}/bus') + r'(,guid=[a-fA-F0-9]{32})?',
                                env.get('DBUS_SESSION_BUS_ADDRESS', ''))):
        raise RuntimeError('Refusing to benchmark against a desktop session')
    for path in (root, run, root / 'config', run / display, run / 'bus'):
        info = path.lstat()
        directory = path.parent != run
        if (info.st_uid != os.getuid() or (directory and (not stat.S_ISDIR(info.st_mode) or info.st_mode & 0o022))
                or (not directory and not stat.S_ISSOCK(info.st_mode))):
            raise RuntimeError('Unexpected benchmark directory or socket')
    return root / 'config' / 'Nextcloud' / 'NextcloudTalkQtNative.conf'


def sample(binary, rows, delay):
    config = private_config()
    config.parent.mkdir(mode=0o700)
    with ThreadingHTTPServer(('127.0.0.1', 0), TalkHandler) as server:
        server.rows = rows
        server.history_time = None
        server.ready = threading.Event()
        server.finished = threading.Event()
        account = json.dumps([{'id': 'qa', 'loginName': 'alice', 'userId': 'alice',
                               'serverUrl': f'http://127.0.0.1:{server.server_port}'}], separators=(',', ':'))
        account = account.replace('\\', r'\\').replace('"', r'\"')
        with config.open('x') as out:
            out.write(f'[accounts]\nlist="@ByteArray({account})"\n[app]\nlastActiveAccountId=qa\n'
                      'playMessageSound=false\nshowNotifications=false\n[credentialStoreFallback]\nqa=fake\n')
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            launched = time.monotonic()
            with subprocess.Popen([binary], stdout=subprocess.DEVNULL) as proc:
                try:
                    proc.wait(timeout=delay)
                    raise RuntimeError('Native desktop exited before sampling')
                except subprocess.TimeoutExpired:
                    if not server.ready.is_set():
                        raise RuntimeError('Expected history cursor not observed; check the build or increase --delay')
                    base = Path('/proc') / str(proc.pid)
                    mem = {line.split(':')[0]: int(line.split()[1])
                           for line in (base / 'smaps_rollup').read_text().splitlines()
                           if line.startswith(('Rss:', 'Pss:'))}
                    fields = (base / 'stat').read_text().rsplit(')', 1)[1].split()
                    ticks = sum(map(int, fields[11:13]))
                finally:
                    proc.kill()
                    proc.wait()
        finally:
            server.finished.set()
            server.shutdown()
    # Server-observed dispatch, not time-to-first-paint. The poll includes
    # the client's own scheduling delay after applying the history model.
    return (mem['Rss'] / 1024, mem['Pss'] / 1024, ticks * 1000 / os.sysconf('SC_CLK_TCK'),
            (server.history_time - launched) * 1000, (server.poll_time - launched) * 1000)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binaries', nargs='+', type=Path)
    parser.add_argument('--runs', type=int, default=3)
    parser.add_argument('--delay', type=float, default=1.8)
    parser.add_argument('--rows', nargs='+', type=int, default=[60, 1000, 5000])
    parser.add_argument('--private-sample', help=argparse.SUPPRESS)
    args = parser.parse_args()
    prefix = 'native-connected: sample '
    if args.private_sample:
        count, delay = args.private_sample.split(':')
        args.rows, args.delay = [int(count)], float(delay)
    if args.runs < 1 or not 1 < args.delay <= 25 or not 1 <= min(args.rows) <= max(args.rows) <= 20000:
        parser.error('Use 1–20000 messages, at least one run and a delay above 1 second and at most 25 seconds')
    if args.private_sample:
        print(prefix + json.dumps(sample(args.binaries[0], args.rows[0], args.delay)))
        return
    script = Path(__file__).resolve().with_name('native-preview-smoke.sh')
    print('rows   RSS MiB   PSS MiB   CPU ms  history ms   poll ms  binary (medians)')
    for rows in args.rows:
        results = {path.resolve(): [] for path in args.binaries}
        for _ in range(args.runs):
            for path, samples in results.items():
                output = subprocess.check_output([script, path, f'--measure={rows}:{args.delay}'], text=True,
                                                 env={'PATH': os.environ['PATH']})
                line, = [line for line in output.splitlines() if line.startswith(prefix)]
                samples.append(json.loads(line.removeprefix(prefix)))
        for path, samples in results.items():
            rss, pss, cpu, history, poll = map(statistics.median, zip(*samples))
            print(f'{rows:4d} {rss:9.1f} {pss:9.1f} {cpu:8.0f} {history:11.0f} {poll:9.0f}  {path}', flush=True)


if __name__ == '__main__':
    main()
