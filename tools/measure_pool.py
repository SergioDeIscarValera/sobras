#!/usr/bin/env python3
"""Measures what Sobras itself costs, on one Linux machine, in about a minute.

    cargo build --release && tools/measure_pool.py target/release/sobras

It makes a pool in a temporary folder, with a worker nearby and another behind
a network as slow as it is told, and prints a table to compare two versions.
"""

import argparse
import os
import re
import socket
import statistics
import subprocess
import tempfile
import threading
import time
from pathlib import Path

TICK = os.sysconf("SC_CLK_TCK")


def slow_road(target, delay):
    """Listens on a port that leads to the target, `delay` seconds away."""
    door = socket.create_server(("127.0.0.1", 0))

    def carry(source, sink):
        arrivals, ready = [], threading.Condition()

        def deliver():
            while True:
                with ready:
                    ready.wait_for(lambda: arrivals)
                    due, data = arrivals.pop(0)
                time.sleep(max(0, due - time.monotonic()))
                try:
                    if not data:
                        sink.shutdown(socket.SHUT_WR)
                        return
                    sink.sendall(data)
                except OSError:
                    return

        threading.Thread(target=deliver, daemon=True).start()
        while True:
            try:
                data = source.recv(1 << 18)
            except OSError:
                data = b""
            with ready:
                arrivals.append((time.monotonic() + delay, data))
                ready.notify()
            if not data:
                return

    def welcome():
        while True:
            near, _ = door.accept()
            far = socket.create_connection(target)
            for one in (near, far):
                one.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            for ends in ((near, far), (far, near)):
                threading.Thread(target=carry, args=ends, daemon=True).start()

    threading.Thread(target=welcome, daemon=True).start()
    return "127.0.0.1:%d" % door.getsockname()[1]


class Pool:
    def __init__(self, program, folder):
        self.program, self.folder, self.running = str(Path(program).resolve()), folder, {}
        self.approved = set()
        serve = self.start("owner", ["serve", "--listen", "127.0.0.1:0"], stdout=subprocess.PIPE)
        text = ""
        while "sobras join" not in text:
            text += serve.stdout.readline()
        self.port = int(re.search(r":(\d+)\.", text)[1])
        self.key = re.search(r"[0-9a-f]{64}", text)[0]

    def start(self, name, words, home=None, **options):
        environment = os.environ | {"SOBRAS_HOME": f"{self.folder}/{home or name}"}
        self.running[name] = subprocess.Popen(
            [self.program, *words], env=environment, text=True, stderr=subprocess.DEVNULL, **options
        )
        return self.running[name]

    def owner(self, *words):
        environment = os.environ | {"SOBRAS_HOME": f"{self.folder}/owner"}
        start = time.monotonic()
        done = subprocess.run(
            [self.program, *words], env=environment, text=True, capture_output=True, cwd=self.folder
        )
        assert done.returncode == 0, done.stderr
        return time.monotonic() - start, done.stdout

    def join(self, home, threads, address=None):
        address = address or f"127.0.0.1:{self.port}"
        self.start(home, ["join", address, self.key, "--threads", str(threads), "--on-battery"])
        if home not in self.approved:
            self.wait(1, "asks to join")
            for line in self.owner("machines")[1].splitlines():
                if "asks to join" in line:
                    self.owner("approve", line[:8])
            self.approved.add(home)
        self.wait(1, "idle")

    def leave(self, home):
        self.running[home].terminate()
        self.running.pop(home).wait()

    def wait(self, count, state):
        for _ in range(200):
            if self.owner("machines")[1].count(state) == count:
                return
            time.sleep(0.05)
        raise SystemExit(f"nobody was ever {state}")

    def memory(self, home):
        """What only this process has, and all it has, in MB."""
        status = Path(f"/proc/{self.running[home].pid}/status").read_text()
        field = lambda name: int(re.search(rf"{name}:\s+(\d+)", status)[1]) / 1024
        return field("RssAnon"), field("VmRSS")

    def cpu(self, home):
        """Seconds of processor, and times it woke up."""
        root = Path(f"/proc/{self.running[home].pid}")
        spent = root.joinpath("stat").read_text().rsplit(")", 1)[1].split()
        woken = sum(
            int(re.search(r"\nvoluntary_ctxt_switches:\s+(\d+)", task.joinpath("status").read_text())[1])
            for task in root.joinpath("task").iterdir()
        )
        return sum(map(int, spent[11:15])) / TICK, woken


def show(name, value, unit):
    print(f"{name:<44}{value:>10.2f} {unit}", flush=True)


def main():
    options = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    options.add_argument("program")
    options.add_argument("--distance", type=float, default=20, help="round trip of the slow network, in ms")
    options.add_argument("--only", choices=PARTS, action="append", help="measure this part, and maybe others")
    options = options.parse_args()
    show("program", os.path.getsize(options.program) / 1e6, "MB")
    # In memory, or it would measure the disk.
    with tempfile.TemporaryDirectory(prefix="sobras-measure-", dir="/dev/shm") as folder:
        pool = Pool(options.program, folder)
        try:
            for part in options.only or PARTS:
                PARTS[part](pool, options)
        finally:
            for program in pool.running.values():
                program.kill()
                program.wait()


def median(ask):
    return statistics.median(ask() for _ in range(5))


def many(pool, count, *more):
    """Milliseconds that each of many pieces takes."""
    command = more if "--" in more else (*more, "--", "true")
    return pool.owner("run", "--each", f"1..{count}", *command)[0] / count * 1000


def idle(pool, _):
    pool.join("near", 1)
    before, start = {home: pool.cpu(home) for home in NAMES}, time.monotonic()
    time.sleep(10)
    for home, name in NAMES.items():
        spent, woken = (now - then for now, then in zip(pool.cpu(home), before[home]))
        seconds = time.monotonic() - start
        own, whole = pool.memory(home)
        show(f"idle {name}, memory of its own", own, "MB")
        show(f"idle {name}, memory with shared pages", whole, "MB")
        show(f"idle {name}, processor", spent / seconds * 1000, "ms/s")
        show(f"idle {name}, times it wakes up", woken / seconds, "/s")
    pool.leave("near")


def pieces(pool, _):
    pool.join("near", 1)
    show("a job of one piece, start to end", median(lambda: many(pool, 1)), "ms")
    before = {home: pool.cpu(home)[0] for home in NAMES}
    show("nearby, each piece on one thread", many(pool, 2000), "ms")
    for home, name in NAMES.items():
        show(f"  processor of the {name}", (pool.cpu(home)[0] - before[home]) / 2000 * 1000, "ms")
    for count in (500, 4000):
        command = ["--to", f"made{count}", "--", "sh", "-c", "echo {} > {}"]
        show(f"  when it makes a file, {count} of them", many(pool, count, *command), "ms")
    pool.leave("near")


def files(pool, _):
    pool.join("near", 1)
    with open(f"{pool.folder}/big", "wb") as file:
        for _ in range(500):
            file.write(os.urandom(1_000_000))
    before = {home: pool.cpu(home)[0] for home in NAMES}
    ask = lambda *words: pool.owner("run", "--input", "big", *words)[0]
    show("500 MB to the coordinator and to the worker", ask("--", "true"), "s")
    show("the same file again", ask("--", "true"), "s")
    show("500 MB back, copied by the command", ask("--to", "back", "--", "cp", "big", "copy"), "s")
    for home, name in NAMES.items():
        show(f"  processor of the {name} for all that", pool.cpu(home)[0] - before[home], "s")
        show(f"  {name}, memory of its own after it", pool.memory(home)[0], "MB")
    os.mkdir(f"{pool.folder}/small")
    for number in range(1000):
        Path(f"{pool.folder}/small/{number}").write_text(str(number))
    show("a folder of 1000 small files", pool.owner("run", "--input", "small", "--", "true")[0], "s")
    pool.leave("near")


def far(pool, options):
    road = slow_road(("127.0.0.1", pool.port), options.distance / 2000)
    for threads in (1, 12):
        pool.join(f"far{threads}", threads, road)
        each = many(pool, 100 * min(threads, 4), "--threads", "1")
        show(f"{options.distance:g} ms away, each piece on {threads} threads", each, "ms")
        command = ["--threads", "1", "--to", "far", "--", "sh", "-c", "echo {} > {}"]
        show("  when it makes a file", many(pool, 100 * min(threads, 4), *command), "ms")
        if threads == 12:
            os.mkdir(f"{pool.folder}/many")
            for number in range(100):
                Path(f"{pool.folder}/many/{number}").write_text(f"many {number}")
            show("  a folder of 100 small files", pool.owner("run", "--input", "many", "--", "true")[0], "s")
        pool.leave(f"far{threads}")


def million(pool, _):
    pool.join("near", 1)
    # It is only listed: nobody waits for it to be done.
    pool.start("sender", ["run", "--each", "1..1000000", "--", "sleep", "9"], home="owner")
    pool.wait(1, "pieces in hand")
    show("a job of a million pieces, in the coordinator", pool.memory("owner")[0], "MB")
    show("  and in the program that sent it", pool.memory("sender")[0], "MB")
    pool.leave("sender")
    pool.leave("near")
    time.sleep(13)
    show("  and in the coordinator once it is forgotten", pool.memory("owner")[0], "MB")


NAMES = {"owner": "coordinator", "near": "worker"}
PARTS = {"idle": idle, "pieces": pieces, "files": files, "far": far, "million": million}


if __name__ == "__main__":
    main()
