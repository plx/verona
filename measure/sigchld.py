"""What a wait for a child does when SIGCHLD is ignored (temporary, for #1540)."""
import errno, os, signal, subprocess, sys, time

ME = os.path.abspath(__file__)


def wait(call):
    start = time.monotonic()
    try:
        result = call()
    except OSError as error:
        result = errno.errorcode[error.errno]
    return f"{result} after {time.monotonic() - start:.1f} s"


def spawn(code):
    return os.posix_spawn("/bin/sh", ["sh", "-c", code], os.environ)


def observe(label):
    print(f"{label}: SIGCHLD is {signal.getsignal(signal.SIGCHLD)!s}")
    seen = {}
    for _ in range(50):
        r = wait(lambda: os.waitstatus_to_exitcode(os.waitpid(spawn("exit 3"), 0)[1])).split(" after")[0]
        seen[r] = seen.get(r, 0) + 1
    print(f"{label}: 50 waits for `exit 3`: {seen}")
    # The child has ended long before the first wait.
    child = spawn("exit 3")
    time.sleep(0.5)
    print(f"{label}: late wait: " + wait(lambda: os.waitstatus_to_exitcode(os.waitpid(child, 0)[1])))
    # Another child of the same process lives on for four seconds.
    other = spawn("sleep 4")
    child = spawn("sleep 0.3; exit 3")
    print(f"{label}: wait beside a child of 4 s: " + wait(lambda: os.waitid(os.P_PID, child, os.WEXITED | os.WNOWAIT)))
    print(f"{label}: then the status: " + wait(lambda: os.waitpid(child, 0)[1]))
    wait(lambda: os.waitpid(other, 0))
    child = spawn("trap '' TERM; sleep 0.3; exit 3")
    print(f"{label}: child's own view: " + subprocess.run(
        [sys.executable, "-c", "import signal; print(signal.getsignal(signal.SIGCHLD).name)"],
        capture_output=True, text=True).stdout.strip())
    wait(lambda: os.waitpid(child, 0))
    sys.stdout.flush()


mode = sys.argv[1] if len(sys.argv) > 1 else "all"
if mode == "all":
    print(sys.platform, os.uname().release)
    sys.stdout.flush()
    for name in ("plain", "exec", "start", "self", "self-then-handler", "exec-then-handler"):
        subprocess.run([sys.executable, ME, name], check=True)
elif mode == "plain":
    observe("nothing ignored")
elif mode == "exec":
    signal.signal(signal.SIGCHLD, signal.SIG_IGN)
    os.execv(sys.executable, [sys.executable, ME, "observe", "launcher ignores and becomes the host"])
elif mode == "start":
    signal.signal(signal.SIGCHLD, signal.SIG_IGN)
    child = os.posix_spawn(sys.executable, [sys.executable, ME, "observe", "launcher ignores and starts the host"], os.environ)
    print("launcher's own wait: " + wait(lambda: os.waitpid(child, 0)[1]))
elif mode == "self":
    signal.signal(signal.SIGCHLD, signal.SIG_IGN)
    observe("host itself ignores")
elif mode == "self-then-handler":
    signal.signal(signal.SIGCHLD, signal.SIG_IGN)
    signal.signal(signal.SIGCHLD, lambda *_: None)
    observe("host itself ignores, then handles")
elif mode == "exec-then-handler":
    signal.signal(signal.SIGCHLD, signal.SIG_IGN)
    os.execv(sys.executable, [sys.executable, ME, "handler", "launcher ignores, host handles"])
elif mode == "handler":
    signal.signal(signal.SIGCHLD, lambda *_: None)
    observe(sys.argv[2])
elif mode == "observe":
    observe(sys.argv[2])
