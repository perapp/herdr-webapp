"""Disposable alternate-screen transcript for the pane sharing browser test."""
import os
from pathlib import Path
import re
import sys
import termios
import tty

fd = sys.stdin.fileno()
saved = termios.tcgetattr(fd)
_, rows = os.get_terminal_size()
height = max(1, rows - 1)
transcript = ['FIRST TRANSCRIPT ENTRY'] + [f'Transcript entry {n:03}' for n in range(1, height + 12)]
bottom = len(transcript) - height
top = bottom
status = 'ORIGINAL SCREEN'
mouse = re.compile(rb'\x1b\[<(\d+);\d+;\d+[Mm]')


def out(text):
    os.write(1, text.encode())


def draw():
    body = '\r\n'.join(transcript[top:top + height])
    out(f'\x1b[?2026h\x1b[H\x1b[2J{body}\r\n{status}\x1b[?2026l')


try:
    tty.setraw(fd)
    out('\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b]7501;state=idle\x1b\\')
    draw()
    Path(sys.argv[1]).touch()
    pending = b''
    while chunk := os.read(fd, 1024):
        pending += chunk
        while pending:
            if match := mouse.match(pending):
                notch = int(match[1])
                top = max(0, top - 1) if notch == 64 else min(bottom, top + 1) if notch == 65 else top
                pending = pending[match.end():]
                draw()
            elif pending.startswith(b'\x1b') and len(pending) < 12:
                break
            else:
                key, pending = pending[:1], pending[1:]
                if key == b'q':
                    sys.exit()
                if key == b'x':
                    status = 'UPDATED SCREEN'
                    draw()
finally:
    out('\x1b[?1006l\x1b[?1000l\x1b[?1049l')
    termios.tcsetattr(fd, termios.TCSADRAIN, saved)
