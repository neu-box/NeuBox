#!/usr/bin/env python3
"""Small stdlib-only toy for equal-priority GPU scheduling on one node.

One node has interchangeable anonymous GPUs; jobs queue by (arrival, submission
order).  A job asks for an all-or-nothing GPU count <= capacity.  gpu==0 is a
CPU-only job: no modeled CPU/memory budget, never uses GPUs, starts at arrival.
Durations only advance discrete simulated time.  No preemption, prediction,
affinity, real GPU work or project imports.

Policies: strict = only the earliest GPU job may start; naive = first-fit over
the whole queue; bounded = first-fit until a job has N bypasses, then the earliest
protected job wins and jobs after it may not consume GPUs while it waits.
Protection is recomputed after every dispatch.  Earlier-than-protected jobs keep
ordinary first-fit among themselves.

Only a successful GPU dispatch credits every earlier still-waiting GPU job it
passes (not just the head).  Arrivals/scans/failed fits/CPU starts do not count.
Counters start at enqueue and survive earlier starts/finishes.  N bounds bypasses,
not wall-clock wait; finite jobs eventually finish, but a finite first-fit stream
does not prove indefinite starvation.

Usage: python experiments/scheduling_bypass.py [all|demo|checks]
"""

from __future__ import annotations

from dataclasses import dataclass
import random
import sys
from typing import Optional


@dataclass(frozen=True)
class Spec:
    id: str
    arrival: int
    gpu: int
    duration: int


@dataclass
class Job:
    id: str
    arrival: int
    gpu: int
    duration: int
    seq: int
    start: Optional[int] = None
    finish: Optional[int] = None
    bypass: int = 0
    byp_start: Optional[int] = None
    dindex: Optional[int] = None  # order among GPU dispatches

    @property
    def key(self) -> tuple[int, int]:
        return (self.arrival, self.seq)

    @property
    def cpu(self) -> bool:
        return self.gpu == 0


@dataclass
class Run:
    policy: str
    n: int
    cap: int
    jobs: dict[str, Job]
    horizon: int
    busy: int

    def job(self, job_id: str) -> Job:
        return self.jobs[job_id]

    def start(self, job_id: str) -> int:
        start = self.jobs[job_id].start
        assert start is not None
        return start

    def wait(self, job_id: str) -> int:
        return self.start(job_id) - self.jobs[job_id].arrival

    def maxbypass(self) -> int:
        return max((j.bypass for j in self.jobs.values()), default=0)

    def idle(self) -> int:
        return self.cap * self.horizon - self.busy


def make_jobs(cap: int, specs: tuple[Spec, ...]) -> list[Job]:
    if cap <= 0:
        raise ValueError("capacity must be positive")
    seen: set[str] = set()
    jobs = []
    for seq, s in enumerate(specs):
        if not s.id or s.id in seen:
            raise ValueError(f"bad/duplicate id: {s.id!r}")
        if s.arrival < 0 or s.duration <= 0 or s.gpu < 0 or s.gpu > cap:
            raise ValueError(f"bad job {s.id}: {s}")
        seen.add(s.id)
        jobs.append(Job(s.id, s.arrival, s.gpu, s.duration, seq))
    return jobs


class Sim:
    def __init__(self, cap: int, specs: tuple[Spec, ...], policy: str, n: int = 0):
        if policy not in ("strict", "naive", "bounded"):
            raise ValueError(policy)
        if type(n) is not int or n < 0:
            raise ValueError("N must be a nonnegative int")
        self.cap, self.policy, self.n = cap, policy, n
        self.jobs = make_jobs(cap, specs)
        self.byid = {j.id: j for j in self.jobs}
        self.pending = sorted(self.jobs, key=lambda j: j.key)
        self.pi = 0
        self.waiting: list[Job] = []
        self.running: list[Job] = []
        self.free = cap
        self.now = 0
        self.gd = 0
        self.busy = sum(j.gpu * j.duration for j in self.jobs)

    def wgpu(self) -> list[Job]:
        return sorted((j for j in self.waiting if not j.cpu), key=lambda j: j.key)

    def start_cpu(self) -> None:
        for j in sorted((j for j in self.waiting if j.cpu), key=lambda j: j.key):
            self.waiting.remove(j)
            j.start, j.finish, j.byp_start = self.now, self.now + j.duration, j.bypass
            self.running.append(j)

    def start_gpu(self, j: Job) -> None:
        self.waiting.remove(j)
        j.start, j.finish = self.now, self.now + j.duration
        j.byp_start, j.dindex = j.bypass, self.gd
        self.gd += 1
        self.free -= j.gpu
        assert self.free >= 0
        self.running.append(j)
        earlier = [x for x in self.waiting if not x.cpu and x.key < j.key]
        for x in earlier:
            x.bypass += 1
            if self.policy == "bounded":
                assert x.bypass <= self.n, "bounded counter exceeded N"

    def dispatch(self) -> None:
        while True:
            q = self.wgpu()
            if not q:
                return
            if self.policy == "strict":
                j = q[0]
                if j.gpu <= self.free:
                    self.start_gpu(j)
                    continue
                return
            if self.policy == "naive":
                j = next((x for x in q if x.gpu <= self.free), None)
                if j:
                    self.start_gpu(j)
                    continue
                return
            protected = [x for x in q if x.bypass >= self.n]
            if protected:
                p = protected[0]
                if p.gpu <= self.free:
                    self.start_gpu(p)
                    continue
                earlier = q[: q.index(p)]
                j = next((x for x in earlier if x.gpu <= self.free), None)
                if j:
                    self.start_gpu(j)
                    continue
                return
            j = next((x for x in q if x.gpu <= self.free), None)
            if j:
                self.start_gpu(j)
                continue
            return

    def run(self) -> Run:
        while True:
            for j in [x for x in self.running if x.finish == self.now]:
                self.running.remove(j)
                if not j.cpu:
                    self.free += j.gpu
            while self.pi < len(self.pending) and self.pending[self.pi].arrival == self.now:
                self.waiting.append(self.pending[self.pi])
                self.pi += 1
            self.start_cpu()
            self.dispatch()
            if all(j.finish is not None for j in self.jobs):
                break
            nexts = []
            if self.pi < len(self.pending):
                nexts.append(self.pending[self.pi].arrival)
            if self.running:
                nexts.append(min(j.finish for j in self.running))
            if not nexts:
                raise RuntimeError("deadlock with waiting jobs")
            self.now = min(nexts)
        horizon = max((j.finish for j in self.jobs), default=0)
        return Run(self.policy, self.n, self.cap, self.byid, horizon, self.busy)


def simulate(cap: int, specs: tuple[Spec, ...], policy: str, n: int = 0) -> Run:
    return Sim(cap, specs, policy, n).run()


KEY = (
    Spec("R1", 0, 1, 10), Spec("R2", 0, 1, 11), Spec("R3", 0, 1, 12),
    Spec("A", 1, 4, 4), Spec("B", 1, 2, 4), Spec("C", 2, 1, 1),
    Spec("D", 3, 1, 1), Spec("E", 4, 1, 1), Spec("F", 5, 1, 1),
    Spec("G", 6, 1, 1), Spec("H", 7, 1, 1), Spec("I", 8, 1, 1),
    Spec("cpu0", 6, 0, 2),
)
STREAM = (
    Spec("R1", 0, 1, 10), Spec("R2", 0, 1, 11), Spec("R3", 0, 1, 12),
    Spec("A", 1, 4, 2),
) + tuple(Spec(f"S{i}", 2 + i, 1, 2) for i in range(10))


def show_workload(cap: int, specs: tuple[Spec, ...]) -> None:
    print(f"Node: {cap} anonymous GPUs, all jobs equal priority; bounded demo N=3.")
    print(f"{'id':<6}{'arrival':>8}{'gpu':>5}{'duration':>10}")
    for s in specs:
        print(f"{s.id:<6}{s.arrival:>8}{s.gpu:>5}{s.duration:>10}")
    print()


def timeline(run: Run) -> None:
    print(f"--- {run.policy}" + (f" N={run.n}" if run.policy == "bounded" else "") + " ---")
    rows = [(j.start, 1, f"start {j.id:<5} gpu={j.gpu} byp={j.byp_start}") for j in run.jobs.values()]
    rows += [(j.finish, 0, f"finish {j.id}") for j in run.jobs.values()]
    for t, _, text in sorted(rows):
        print(f"{t:>4} {text}")
    print()


def swb(run: Run, job_id: str) -> str:
    return f"{run.start(job_id)}/{run.wait(job_id)}/{run.job(job_id).bypass}"


def summary(title: str, runs: list[Run], byp_ids: tuple[str, ...], start_ids: tuple[str, ...]) -> None:
    print(title)
    print(f"{'policy':<12}" + "".join(f"{x:>12}" for x in byp_ids)
          + "".join(f"{x:>4}" for x in start_ids)
          + f"{'horiz':>7}{'idle':>6}{'maxbyp':>8}")
    for r in runs:
        label = f"bounded N={r.n}" if r.policy == "bounded" else r.policy
        print(f"{label:<12}" + "".join(f"{swb(r, x):>12}" for x in byp_ids)
              + "".join(f"{r.start(x):>4}" for x in start_ids)
              + f"{r.horizon:>7}{r.idle():>6}{r.maxbypass():>8}")


def run_demo() -> None:
    show_workload(4, KEY)
    key_runs = [simulate(4, KEY, "strict"), simulate(4, KEY, "naive"),
                simulate(4, KEY, "bounded", 3)]
    for r in key_runs:
        timeline(r)
    summary("=== key workload: start/wait/bypass (A,B), start (1-GPU jobs) ===",
            key_runs, ("A", "B"), ("C", "D", "E", "F", "G", "H", "I", "cpu0"))
    b = key_runs[-1].job("B")
    print(f"B after A starts: A@{key_runs[-1].start('A')} -> B@{b.start}, "
          f"bypass_at_start={b.byp_start}, final={b.bypass} (not reset).")
    print("Fairness is relative queue order: bounded improves A's wait vs naive, but "
          "B and later small jobs wait longer. It does not improve every wait.\n")
    stream_runs = [simulate(4, STREAM, "strict"), simulate(4, STREAM, "naive"),
                   simulate(4, STREAM, "bounded", 3)]
    summary("=== sustained staggered 1-GPU stream: big A vs 10 small jobs ===",
            stream_runs, ("A",), ("S0", "S1", "S2", "S3", "S9"))
    print("Naive lets the 1-GPU stream keep passing A; bounded protects A after N "
          "bypasses but postpones S3-S9. Strict FIFO protects A from the start.\n")


def expected_bypass(run: Run, job: Job) -> int:
    if job.cpu:
        return 0
    assert job.dindex is not None
    return sum(1 for o in run.jobs.values()
               if not o.cpu and o.dindex is not None
               and o.key > job.key and o.dindex < job.dindex)


def assert_run(run: Run) -> None:
    for j in run.jobs.values():
        assert j.start is not None and j.finish is not None
        assert j.start >= j.arrival and j.finish == j.start + j.duration
        if j.cpu:
            assert j.start == j.arrival and j.bypass == 0 and j.byp_start == 0
        else:
            assert j.bypass == expected_bypass(run, j), f"bypass ledger: {j.id}"
            if run.policy == "bounded":
                assert j.bypass <= run.n
    starts = [j.id for j in run.jobs.values() if j.start is not None]
    assert len(starts) == len(run.jobs) == len(set(starts))
    intervals = []
    for j in run.jobs.values():
        if not j.cpu:
            intervals += [(j.start, j.gpu), (j.finish, -j.gpu)]
    used = 0
    for _, delta in sorted(intervals, key=lambda x: (x[0], x[1])):
        used += delta
        assert 0 <= used <= run.cap
    if run.policy == "strict" or (run.policy == "bounded" and run.n == 0):
        gpu_starts = sorted((j for j in run.jobs.values() if not j.cpu),
                            key=lambda j: j.dindex if j.dindex is not None else -1)
        assert gpu_starts == sorted(gpu_starts, key=lambda j: j.key)


def run_checks() -> None:
    # Key A/B counterexample: starts, credits, idle tradeoff, B not reset.
    strict, naive = simulate(4, KEY, "strict"), simulate(4, KEY, "naive")
    bounded = simulate(4, KEY, "bounded", 3)
    for r in (strict, naive, bounded):
        assert_run(r)
    assert (strict.start("A"), strict.start("B")) == (12, 16)
    assert (naive.start("A"), naive.start("B")) == (14, 10)
    assert (bounded.start("A"), bounded.start("B")) == (12, 16)
    assert (strict.start("C"), bounded.start("C")) == (16, 2)
    assert (naive.job("A").bypass, naive.job("B").bypass) == (8, 7)
    assert (bounded.job("A").bypass, bounded.job("B").bypass) == (3, 3)
    assert [strict.maxbypass(), naive.maxbypass(), bounded.maxbypass()] == [0, 8, 3]
    assert naive.start("A") > bounded.start("A")
    assert bounded.job("B").byp_start == 3 and bounded.job("B").finish is not None
    assert (strict.idle(), naive.idle(), bounded.idle()) == (16, 8, 16)
    assert max(j.finish for j in bounded.jobs.values() if j.key < bounded.job("A").key) == 12
    assert bounded.start("cpu0") == 6
    print("ok - key A/B counterexample, idle tradeoff, B credit persists")

    # A later dispatch credits X and Y, not just the queue head.
    specs = (Spec("R", 0, 4, 5), Spec("X", 1, 3, 1),
             Spec("Y", 1, 3, 1), Spec("Z", 1, 1, 1))
    r = simulate(6, specs, "naive")
    assert_run(r)
    assert (r.job("X").bypass, r.job("Y").bypass) == (1, 1)
    print("ok - all passed earlier GPU jobs credited")

    # CPU-only independence and no waiting merely to earn protection.
    specs = (Spec("R", 0, 1, 5), Spec("A", 1, 2, 1),
             Spec("cpu", 1, 0, 2), Spec("B", 1, 1, 1))
    r = simulate(2, specs, "bounded", 3)
    assert_run(r)
    assert r.start("cpu") == 1 and r.start("B") == 1
    assert r.job("A").bypass == 1 and r.start("A") == 5
    print("ok - CPU-only independence and immediate fitting start")

    # Same-time burst: recompute protection after each dispatch.
    specs = (Spec("R", 0, 6, 5), Spec("A", 1, 5, 1), Spec("B", 1, 5, 1),
             Spec("C", 1, 1, 1), Spec("D", 1, 1, 1), Spec("E", 1, 1, 1),
             Spec("F", 1, 1, 1))
    bounded, naive = simulate(10, specs, "bounded", 3), simulate(10, specs, "naive")
    for r in (bounded, naive):
        assert_run(r)
    assert [bounded.start(x) for x in ("C", "D", "E")] == [1, 1, 1]
    assert bounded.start("F") == 6
    assert (bounded.job("A").bypass, bounded.job("B").bypass) == (3, 3)
    assert (naive.job("A").bypass, naive.job("B").bypass) == (4, 4)
    print("ok - same-time burst cannot overshoot N")

    # N=0 is strict FIFO; N=1 protects after one bypass.
    zero = simulate(4, KEY, "bounded", 0)
    assert_run(zero)
    for s in KEY:
        if s.gpu > 0:
            assert zero.start(s.id) == strict.start(s.id)
    one = simulate(4, KEY, "bounded", 1)
    assert_run(one)
    assert (one.start("A"), one.start("B"), one.start("C")) == (12, 16, 2)
    assert one.job("A").bypass == one.job("B").bypass == 1
    print("ok - N=0 strict FIFO / N=1 protection")

    # Invalid jobs/N rejected.
    bad = [
        (4, (Spec("big", 0, 5, 1),)), (4, (Spec("zero", 0, 1, 0),)),
        (4, (Spec("neg", 0, -1, 1),)), (4, (Spec("arr", -1, 1, 1),)),
        (4, (Spec("dup", 0, 1, 1), Spec("dup", 1, 1, 1))),
    ]
    for cap, specs in bad:
        try:
            simulate(cap, specs, "naive")
        except ValueError:
            pass
        else:
            raise AssertionError(f"invalid workload accepted: {specs}")
    for n in (-1, 1.5, True):
        try:
            simulate(4, (Spec("a", 0, 1, 1),), "bounded", n)  # type: ignore[arg-type]
        except ValueError:
            pass
        else:
            raise AssertionError(f"invalid N accepted: {n!r}")
    print("ok - invalid oversized/zero-duration/N rejected")

    # Sustained staggered stream: naive postpones A, bounded protects it.
    naive = simulate(4, STREAM, "naive")
    bounded = simulate(4, STREAM, "bounded", 3)
    for r in (naive, bounded):
        assert_run(r)
    assert naive.start("A") == 14 and bounded.start("A") == 12
    assert (naive.job("A").bypass, bounded.job("A").bypass) == (10, 3)
    assert naive.start("S3") == 8 and bounded.start("S3") == 14
    print("ok - sustained stream postponement vs bounded protection")

    # Seeded sweep: finite completion, no over-allocation/duplicate/before-arrival,
    # exact bypass ledger, bounded counters <= N, N=0 == strict.
    rng = random.Random(20240517)
    for _ in range(20):
        cap = rng.randint(2, 6)
        specs = tuple(Spec(f"j{i}", rng.randint(0, 8),
                           0 if rng.random() < 0.25 else rng.randint(1, cap),
                           rng.randint(1, 4))
                      for i in range(rng.randint(1, 8)))
        strict = simulate(cap, specs, "strict")
        assert_run(strict)
        for policy, n in (("naive", 0), ("bounded", 0), ("bounded", 1), ("bounded", 3)):
            r = simulate(cap, specs, policy, n)
            assert_run(r)
            if policy == "bounded" and n == 0:
                for s in specs:
                    if s.gpu > 0:
                        assert r.start(s.id) == strict.start(s.id)
    print("ok - seeded randomized invariant sweep")


def main(argv: list[str]) -> int:
    mode = argv[1] if len(argv) > 1 else "all"
    if mode not in ("all", "demo", "checks"):
        print(f"usage: {argv[0]} [all|demo|checks]", file=sys.stderr)
        return 2
    if mode in ("all", "demo"):
        run_demo()
    if mode in ("all", "checks"):
        run_checks()
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
