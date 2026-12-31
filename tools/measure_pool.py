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
    options = options.parse_args()
    with tempfile.TemporaryDirectory(prefix="sobras-measure-") as folder:
        pool = Pool(options.program, folder)
        try:
            measure(pool, options.distance, folder)
        finally:
            for program in pool.running.values():
                program.kill()
                program.wait()


def measure(pool, distance, folder):
    median = lambda ask: statistics.median(ask() for _ in range(5))
    show("program", os.path.getsize(pool.program) / 1e6, "MB")
    pool.join("near", 1)
    before, start = {home: pool.cpu(home) for home in ("owner", "near")}, time.monotonic()
    time.sleep(10)
    for home, name in (("owner", "coordinator"), ("near", "worker")):
        spent, woken = (now - then for now, then in zip(pool.cpu(home), before[home]))
        seconds = time.monotonic() - start
        own, whole = pool.memory(home)
        show(f"idle {name}, memory of its own", own, "MB")
        show(f"idle {name}, memory with shared pages", whole, "MB")
        show(f"idle {name}, processor", spent / seconds * 1000, "ms/s")
        show(f"idle {name}, times it wakes up", woken / seconds, "/s")

    show("a job of one piece, start to end", median(lambda: pool.owner("run", "--", "true")[0]) * 1000, "ms")
    count = 2000
    many = lambda n, *more: pool.owner("run", "--each", f"1..{n}", *more, "--", "true")[0]
    before = {home: pool.cpu(home)[0] for home in ("owner", "near")}
    show("nearby, each piece on one thread", many(count) / count * 1000, "ms")
    for home, name in (("owner", "coordinator"), ("near", "worker")):
        show(f"  processor of the {name}", (pool.cpu(home)[0] - before[home]) / count * 1000, "ms")
    for count in (500, 4000):
        words = ["--to", f"made{count}", "--each", f"1..{count}", "--", "sh", "-c", "echo {} > {}"]
        show(f"  when it makes a file, {count} of them", pool.owner("run", *words)[0] / count * 1000, "ms")
    # The million is only listed: nobody waits for it to be done.
    listed = pool.start("owner-job", ["run", "--each", "1..1000000", "--", "sleep", "9"], home="owner")
    pool.wait(1, "pieces in hand")
    show("a job of a million pieces, in the coordinator", pool.memory("owner")[0], "MB")
    show("  and in the program that sent it", pool.memory("owner-job")[0], "MB")
    listed.terminate()
    pool.leave("near")
    # The job is only forgotten when nobody has asked about it for a while.
    time.sleep(12)
    pool.join("near", 1)

    size = 1_000_000_000
    with open(f"{folder}/big", "wb") as file:
        for _ in range(size // 1_000_000):
            file.write(os.urandom(1_000_000))
    send = pool.owner("run", "--input", "big", "--", "true")[0]
    again = pool.owner("run", "--input", "big", "--", "true")[0]
    back = pool.owner("run", "--input", "big", "--to", "back", "--", "cp", "big", "copy")[0]
    show("1 GB to the coordinator and to the worker", send, "s")
    show("the same file again", again, "s")
    show("1 GB back, copied by the command", back, "s")
    for home, name in (("owner", "coordinator"), ("near", "worker")):
        show(f"{name}, memory of its own after that", pool.memory(home)[0], "MB")
    pool.leave("near")

    road = slow_road(("127.0.0.1", pool.port), distance / 2000)
    for threads in (1, 12):
        pool.join(f"far{threads}", threads, road)
        count = 100 * min(threads, 4)
        each = many(count, "--threads", "1") / count * 1000
        show(f"{distance:g} ms away, each piece on {threads} threads", each, "ms")
        pool.leave(f"far{threads}")


if __name__ == "__main__":
    main()
