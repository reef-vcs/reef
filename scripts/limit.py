"""`limit.py <seconds> <what> <command...>`: macOS has no `timeout`.

The command gets a process group of its own. If it has not ended in time, the whole group is
killed, `<what>` is named on stderr and the exit status is 1; otherwise the status is the
command's.
"""

import os
import signal
import subprocess
import sys

seconds, what = int(sys.argv[1]), sys.argv[2]
signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
child = subprocess.Popen(sys.argv[3:], start_new_session=True)
try:
    status = child.wait(seconds)
    sys.exit(status if status >= 0 else 128 - status)
except subprocess.TimeoutExpired:
    sys.exit(f"error: {what} did not end within {seconds} s")
finally:
    if child.returncode is None:
        os.killpg(child.pid, signal.SIGKILL)
