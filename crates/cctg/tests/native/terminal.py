"""A real hidden terminal for the opt-in CLI smoke test, never used by cctg."""

import os
import struct
import subprocess
import sys
import threading
import time


class Terminal:
    def __init__(self, argv, cwd, env):
        self.output = bytearray()
        self.windows = sys.platform == "win32"
        if self.windows:
            self._windows(argv, cwd, env)
        else:
            import fcntl
            import pty
            import termios

            pid, master = pty.fork()
            if pid == 0:
                try:
                    os.chdir(cwd)
                    fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 44, 150, 0, 0))
                    os.execvpe(argv[0], argv, env)
                finally:
                    os._exit(127)
            self.pid = pid
            self.reader = self.writer = master
        self.thread = threading.Thread(target=self._read, daemon=True)
        self.thread.start()

    def _windows(self, argv, cwd, env):
        # STARTUPINFOEX with PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE. The short
        # child harness opens the console handles rather than inheriting the
        # smoke test runner's redirected stdin/stdout.
        import ctypes as c
        import msvcrt

        if c.sizeof(c.c_void_p) != 8:
            raise RuntimeError("The Windows smoke test needs 64-bit Python")
        kernel = c.WinDLL("kernel32", use_last_error=True)
        pointer = c.c_void_p
        cin, self.writer = os.pipe()
        self.reader, cout = os.pipe()
        pc = pointer()
        rc = kernel.CreatePseudoConsole(
            150 | (44 << 16),
            pointer(msvcrt.get_osfhandle(cin)),
            pointer(msvcrt.get_osfhandle(cout)),
            0,
            c.byref(pc),
        )
        os.close(cin)
        os.close(cout)
        if rc:
            raise c.WinError()
        size = c.c_size_t()
        kernel.InitializeProcThreadAttributeList(None, 1, 0, c.byref(size))
        attrs = c.create_string_buffer(size.value)
        if not kernel.InitializeProcThreadAttributeList(attrs, 1, 0, c.byref(size)):
            raise c.WinError()
        if not kernel.UpdateProcThreadAttribute(attrs, 0, 0x20016, pc, 8, None, None):
            raise c.WinError()
        startup = c.create_string_buffer(112)
        c.c_ulong.from_buffer(startup).value = len(startup)
        pointer.from_buffer(startup, 104).value = c.addressof(attrs)
        process = c.create_string_buffer(24)
        child = (
            'import os,subprocess,sys; i=os.open("CONIN$",os.O_RDWR); '
            'o=os.open("CONOUT$",os.O_RDWR); '
            'p=subprocess.Popen(sys.argv[1:],stdin=i,stdout=o,stderr=o)\n'
            'while True:\n'
            ' try: sys.exit(p.wait())\n'
            ' except KeyboardInterrupt: pass\n'
        )
        command = c.create_unicode_buffer(subprocess.list2cmdline([sys.executable, "-c", child, *argv]))
        block = "".join(f"{k}={v}\0" for k, v in sorted(env.items(), key=lambda p: p[0].upper()))
        variables = c.create_unicode_buffer(block + "\0")
        try:
            if not kernel.CreateProcessW(
                None, command, None, None, False, 0x80400, variables, str(cwd), startup, process
            ):
                raise c.WinError()
        finally:
            kernel.DeleteProcThreadAttributeList(attrs)
        self.process = pointer.from_buffer_copy(process)
        kernel.CloseHandle(pointer.from_buffer_copy(process, 8))
        self.pc = pc
        self.kernel = kernel

    def _read(self):
        try:
            while True:
                data = os.read(self.reader, 16384)
                if not data:
                    return
                self.output.extend(data)
                if len(self.output) > 4_000_000:
                    del self.output[:2_000_000]
                if b"\x1b[6n" in data:
                    os.write(self.writer, b"\x1b[1;1R")
        except OSError:
            pass

    def enter(self, text):
        os.write(self.writer, text.encode())
        time.sleep(0.35)
        os.write(self.writer, b"\r")

    def escape(self):
        os.write(self.writer, b"\x1b")

    def close(self):
        # Never submit Enter to a possibly open approval dialog.
        try:
            for _ in range(3):
                os.write(self.writer, b"\x03")
                time.sleep(0.3)
        except OSError:
            pass
        if self.windows:
            if self.kernel.WaitForSingleObject(self.process, 8000) == 258:
                self.kernel.TerminateProcess(self.process, 1)
            self.kernel.ClosePseudoConsole(self.pc)
            self.kernel.CloseHandle(self.process)
            os.close(self.writer)
        else:
            import signal

            deadline = time.monotonic() + 8
            while os.waitpid(self.pid, os.WNOHANG)[0] == 0:
                if time.monotonic() > deadline:
                    os.kill(self.pid, signal.SIGTERM)
                    os.waitpid(self.pid, 0)
                    break
                time.sleep(0.1)
        self.thread.join(1)
        os.close(self.reader)
