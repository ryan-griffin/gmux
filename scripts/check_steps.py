"""Run check commands with logs, deadlines, and cleanup after interruption."""
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from contextlib import contextmanager
from dataclasses import dataclass
import os
from pathlib import Path
import signal
import subprocess
import threading
import time

ROOT = Path(__file__).resolve().parent.parent
LOGS = ROOT / "artifacts" / "check"
# Report running steps after this many seconds without output.
QUIET_SECONDS = 30


@dataclass(frozen=True)
class Step:
    name: str
    command: list
    timeout: int
    rerun: str

    @property
    def log(self):
        return LOGS / f"{self.name}.log"


@contextmanager
def signals_stop_steps():
    """Turn termination signals into exceptions, so that running steps are stopped."""
    # Steps in their own sessions outlive a terminated runner unless it stops them.
    # Signals the caller ignored, as nohup does, stay ignored here. A handler does
    # that for SIGINT so steps, which would inherit the setting, can still clean up.
    previous = {number: signal.getsignal(number) for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
    if previous[signal.SIGINT] is signal.SIG_IGN:
        signal.signal(signal.SIGINT, lambda *_: None)

    def stop(number, _):
        raise SystemExit(128 + number)

    for number in (signal.SIGTERM, signal.SIGHUP):
        if previous[number] is not signal.SIG_IGN:
            signal.signal(number, stop)
    try:
        yield
    finally:
        for number, handler in previous.items():
            signal.signal(number, handler)


def stop_session(process):
    if process.poll() is None:
        # Interrupt first so a suite's fixtures stop their detached daemons. Repeat it for a
        # suite that missed it: Python drops an interrupt during some imports, and a native
        # session ignores one until its inner process starts.
        for _ in range(2):
            os.killpg(process.pid, signal.SIGINT)
            try:
                process.wait(timeout=10)
                break
            except subprocess.TimeoutExpired:
                pass
    # Then end whatever remains in the step's session, however it exited.
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    process.wait()


class Runner:
    def __init__(self, verbose=False):
        self.verbose = verbose
        self.interrupted = threading.Event()
        self.lock = threading.Lock()
        self.last_output = time.monotonic()
        self.running = {}
        LOGS.mkdir(parents=True, exist_ok=True)

    def say(self, text):
        with self.lock:
            print(text, flush=True)
            self.last_output = time.monotonic()

    def run(self, steps, jobs=1):
        """Run every step, at most `jobs` at once, and return those that failed."""
        failed = []
        with ThreadPoolExecutor(jobs) as executor:
            try:
                pending = {executor.submit(self._run_step, step, jobs > 1): step for step in steps}
                while pending:
                    done, _ = wait(pending, timeout=1, return_when=FIRST_COMPLETED)
                    for future in done:
                        step = pending.pop(future)
                        if not future.result():
                            failed.append(step)
                    if time.monotonic() - self.last_output > QUIET_SECONDS:
                        self.say("Still running: " + ", ".join(
                            f"{name} ({time.monotonic() - started:.0f}s)"
                            for name, started in list(self.running.items())))
            except BaseException:
                self.interrupted.set()
                raise
        return failed

    def _run_step(self, step, shared):
        if self.interrupted.is_set():
            return False
        started = self.running[step.name] = time.monotonic()
        failure = None
        # A file, unlike a pipe, cannot block on a daemon that outlives its suite.
        with step.log.open("w") as output, step.log.open("rb") as reader:
            # Its own session keeps Ctrl+C from reaching the step a second time during cleanup.
            process = subprocess.Popen(step.command, cwd=ROOT, stdin=subprocess.DEVNULL, stdout=output,
                                       stderr=subprocess.STDOUT, start_new_session=True,
                                       env=dict(os.environ, PYTHONUNBUFFERED="1"))
            try:
                while failure is None:
                    try:
                        if status := process.wait(timeout=0.2):
                            failure = f"exit status {status}"
                        break
                    except subprocess.TimeoutExpired:
                        if self.interrupted.is_set():
                            failure = "interrupted"
                        elif time.monotonic() - started > step.timeout:
                            failure = f"timed out after {step.timeout} seconds"
                    if self.verbose:
                        self._stream(reader, step, shared)
            finally:
                stop_session(process)
            del self.running[step.name]
            if self.verbose:
                self._stream(reader, step, shared, final=True)
            report = f"{'FAIL' if failure else 'PASS'} {step.name} {time.monotonic() - started:.1f}s"
            if failure:
                report += f" ({failure})"
            report += f"  {step.log.relative_to(ROOT)}"
            if failure and not self.interrupted.is_set():
                # Streamed output is already on screen.
                report += "\n" + reader.read().decode(errors="replace").rstrip("\n") + f"\nRerun {step.name}: {step.rerun}"
            self.say(report)
        return failure is None

    def _stream(self, reader, step, shared, final=False):
        data = reader.read()
        if not final:
            # Leave an unfinished line for the next pass.
            end = data.rfind(b"\n") + 1
            reader.seek(end - len(data), os.SEEK_CUR)
            data = data[:end]
        if data:
            prefix = f"[{step.name}] " if shared else ""
            text = data.decode(errors="replace").removesuffix("\n")
            self.say("\n".join(prefix + line for line in text.split("\n")))
