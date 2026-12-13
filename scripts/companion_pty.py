#!/usr/bin/env python3
"""Linux PTY check of the real full-screen offline desk; requires a disposable PG."""
from pathlib import Path
import argparse, json, os, subprocess
from continuity_replay import fixture

def main():
    if not __debug__:
        raise RuntimeError('Run with assertions enabled.')
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, default=Path('target/debug/yunqiagent'))
    with fixture(parser.parse_args().binary) as r:

        def c(*args):
            return json.loads(r.command('companion', '--json', *args))
        import re, pty, termios, fcntl, struct, select, time
        c('start', '纸帆小队', '做一本手工书')
        m, s = pty.openpty()
        fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack('HHHH', 26, 118, 0, 0))
        env = {k: v for k, v in r.env.items() if not k.startswith('YQ_LLM')}
        env.update(TERM='xterm-256color', LANG='C.UTF-8')
        p = subprocess.Popen([r.binary, 'companion', 'desk'], stdin=s, stdout=s, stderr=s, cwd=r.tmp, env=env)

        def get_until(target):
            deadline = time.monotonic() + 3.5
            buf = b''
            while time.monotonic() < deadline and p.poll() is None:
                rs, _, _ = select.select([m], [], [], 0.2)
                if rs:
                    buf += os.read(m, 262144)
                clean = re.sub(b'\\x1b\\[[0-9;?]*[a-zA-Z~]', b'', buf)
                if target.encode() in clean:
                    return clean
            raise AssertionError((target, clean[:1500].decode(errors='ignore')))
        try:
            before = get_until('有记录')
            assert '纸帆小队'.encode() not in before
            os.write(m, b'\x1bOQ')
            get_until('纸帆小队')
            os.write(m, b'\x1bOQ')
            get_until('输入')

            def submit(line, expected):
                os.write(m, b'\x1b[200~' + line.encode() + b'\x1b[201~\r')
                get_until(expected)
            submit('/记下 关于离线灯塔，我还要核对潮汐。', '已记下原话')
            row, = c('checkin', 'candidates')
            assert row['origin'] == '手记/desk' and '核对潮汐' in row['quote']
            submit(f"/回访 约 {row['turn_no']} 2h", '不会向外发消息')
            assert len(c('checkin', 'list', '--all')) == 1
            submit(f"/记下 #{row['turn_no']} 关于离线灯塔，已完成。", '旧回访不再显示')
            assert not c('checkin', 'list', '--all')
            submit('/回来', '未指定离开时间')
            assert r.sql('SELECT count(*) FROM sessions') == '0'
            os.write(m, b'\x11')
            assert p.wait(timeout=3) == 0
        finally:
            if p.poll() is None:
                p.terminate()
                p.wait(timeout=2)
            os.close(m)
            os.close(s)
        assert not r.server.captured
        print('PASS terminal PTY: no provider configured, default privacy, F2 open/close, note to check-in to closure, clean quit')
if __name__ == '__main__':
    main()
