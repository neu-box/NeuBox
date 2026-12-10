#!/usr/bin/env python3
"""Stdlib-only toy: equal-priority GPU scheduling with saved start budgets.

One node, C interchangeable GPUs, all-or-nothing nonpreemptive jobs.  Each job
has a known hard timeout p: simulated run time is min(hidden actual, p), so a
job never outlives its reservation.  The planner never sees the hidden actual;
only the discrete-event part does, when a completion/timeout occurs.

At admission a queued job gets immutable b (reference start) and
L = b + min(Dmax, D1*(1+beta*log2(g))).  Simultaneous arrivals are admitted in
(arrival, input) order.  A dynamic arrival is appended FIFO to the current
committed plan: old planned starts are not moved, and the new b is the first
feasible start at/after all old queued starts.  Old b/L values are never reset
or extended.  The budget is extra delay beyond that saved baseline, not time
since arrival.

A replan only moves WAITING jobs.  Running jobs are fixed occupancy until their
hard limits.  Candidate plans are all permutations of the waiting queue with
each job placed at its earliest feasible start (and start times nondecreasing
in that permutation).  Feasibility requires every queued start <= its saved L.
Cost: J = Cmax + lambda * sum(g_i * max(0, s_i-b_i)).  Running jobs are part of
Cmax.  This is a tiny offline reference search, not a certified global optimizer
or an online Pareto guarantee.  An independent integer-grid oracle is used on
tiny checks only.

Limitation: a running job with no known hard limit cannot get a finite ETA from
this model.  The simulator's private actual duration is deliberately not used to
invent one; such input is unsupported here.

Usage: python3 experiments/scheduling_budget.py [all|demo|checks]
"""

from __future__ import annotations

from dataclasses import dataclass
from itertools import permutations, product
import math
import random
import sys
from typing import Optional

EPS = 1e-9
MAX_WAITING = 8


@dataclass(frozen=True)
class Spec:
    id: str
    arrival: int
    gpu: int
    timeout: int
    actual: Optional[int] = None  # engine-only; planner never reads this


@dataclass(frozen=True)
class RunningSpec:
    id: str
    gpu: int
    timeout: int
    actual: Optional[int] = None
    start: int = 0


@dataclass(frozen=True)
class Block:
    id: str
    gpu: int
    start: int
    finish: int


@dataclass
class Job:
    id: str
    arrival: int
    gpu: int
    timeout: int
    actual: int
    seq: int
    state: str = "waiting"
    start: Optional[int] = None
    finish: Optional[int] = None
    hard_finish: Optional[int] = None
    b: Optional[int] = None
    L: Optional[float] = None
    planned_start: Optional[int] = None
    admitted_at: Optional[int] = None

    @property
    def key(self) -> tuple[int, int]:
        return (self.arrival, self.seq)


@dataclass
class Plan:
    order: tuple[str, ...]
    starts: dict[str, int]
    cmax: int
    delay: float
    objective: float


class ScheduleError(RuntimeError):
    pass


def budget(g: int, D1: float = 5.0, beta: float = 0.5, Dmax: float = 10.0) -> float:
    return min(Dmax, D1 * (1.0 + beta * math.log2(g)))


def capacity_ok(blocks: list[Block], cap: int) -> bool:
    events: list[tuple[int, int]] = []
    for b in blocks:
        events.append((b.start, b.gpu))
        events.append((b.finish, -b.gpu))
    used = 0
    # At equal times, releases (-gpu) sort before starts (+gpu).
    for _, delta in sorted(events, key=lambda x: (x[0], x[1])):
        used += delta
        if used > cap:
            return False
    return True


def earliest_start(gpu: int, duration: int, release: int,
                   blocks: list[Block], cap: int) -> int:
    candidates = {release}
    candidates.update(b.finish for b in blocks if b.finish >= release)
    for t in sorted(candidates):
        if t < release:
            continue
        if capacity_ok(blocks + [Block("_new", gpu, t, t + duration)], cap):
            return t
    raise AssertionError("finite blocks must eventually leave room")


def place_order(order: tuple[str, ...], now: int, cap: int,
                running: list[Block], jobs: dict[str, Job],
                enforce_budget: bool = True) -> tuple[dict[str, int],
                                                      list[tuple[str, int, float]]]:
    """Place a start order greedily; return starts and all budget violations."""
    blocks = list(running)
    starts: dict[str, int] = {}
    violations: list[tuple[str, int, float]] = []
    previous = now
    for jid in order:
        j = jobs[jid]
        release = max(now, j.arrival, previous)
        s = earliest_start(j.gpu, j.timeout, release, blocks, cap)
        starts[jid] = s
        assert j.L is not None
        if s > j.L + EPS:
            violations.append((jid, s, j.L))
            if enforce_budget:
                return starts, violations
        blocks.append(Block(jid, j.gpu, s, s + j.timeout))
        previous = s
    return starts, violations


def enumerate_plans(now: int, cap: int, running: list[Block],
                    waiting: list[Job], lam: float) -> list[Plan]:
    if len(waiting) > MAX_WAITING:
        raise ScheduleError(f"toy enumerator supports <= {MAX_WAITING} waiting jobs")
    base_cmax = max([now] + [b.finish for b in running])
    if not waiting:
        return [Plan((), {}, base_cmax, 0.0, float(base_cmax))]
    jobs = {j.id: j for j in waiting}
    fifo = sorted(waiting, key=lambda j: j.key)
    plans: list[Plan] = []
    for perm in permutations(fifo):
        order = tuple(j.id for j in perm)
        starts, violations = place_order(order, now, cap, running, jobs)
        if violations:
            continue
        cmax = max([base_cmax] + [s + jobs[jid].timeout
                                  for jid, s in starts.items()])
        delay = sum(jobs[jid].gpu * max(0, s - jobs[jid].b)  # type: ignore[operator]
                    for jid, s in starts.items())
        plans.append(Plan(order, starts, cmax, float(delay),
                          cmax + lam * float(delay)))
    return plans


def plan_key(p: Plan, waiting: list[Job], now: int) -> tuple:
    fifo = sorted(waiting, key=lambda j: j.key)
    pos = {j.id: i for i, j in enumerate(fifo)}
    deviation = sum(abs(p.starts[j.id] -
                        (j.planned_start if j.planned_start is not None else j.b))
                    for j in waiting)
    return (round(p.objective, 9), deviation,
            tuple(pos[jid] for jid in p.order))


def choose_plan(now: int, cap: int, running: list[Block],
                waiting: list[Job], lam: float) -> Optional[Plan]:
    plans = enumerate_plans(now, cap, running, waiting, lam)
    return min(plans, key=lambda p: plan_key(p, waiting, now)) if plans else None


def infeasible_message(now: int, cap: int, running: list[Block],
                       waiting: list[Job]) -> str:
    lines = [f"infeasible constrained replan at t={now}, cap={cap}: "
             "no order satisfies every saved latest start; budgets are NOT extended"]
    lines.append("running hard reservations: " + (", ".join(
        f"{b.id} g={b.gpu} [{b.start},{b.finish})" for b in running) or "none"))
    lines.append("waiting saved anchors: " + ", ".join(
        f"{j.id} g={j.gpu} p={j.timeout} b={j.b} L={j.L:g}" for j in waiting))
    return "\n".join(lines)


def schedule_or_raise(now: int, cap: int, running: list[Block],
                      waiting: list[Job], lam: float) -> Plan:
    best = choose_plan(now, cap, running, waiting, lam)
    if best is None:
        raise ScheduleError(infeasible_message(now, cap, running, waiting))
    return best


def _is_num(v: object) -> bool:
    return (not isinstance(v, bool) and isinstance(v, (int, float))
            and math.isfinite(float(v)))


def _check_int(name: str, v: object, minimum: int) -> int:
    if isinstance(v, bool) or not isinstance(v, int) or v < minimum:
        raise ValueError(f"{name} must be an int >= {minimum}: {v!r}")
    return v


class Sim:
    def __init__(self, cap: int, specs: tuple[Spec, ...], *,
                 initial_running: tuple[RunningSpec, ...] = (),
                 D1: float = 5.0, beta: float = 0.5, Dmax: float = 10.0,
                 lam: float = 0.5):
        self.cap = _check_int("capacity", cap, 1)
        for name, v in (("D1", D1), ("beta", beta), ("Dmax", Dmax), ("lambda", lam)):
            if not _is_num(v) or float(v) < 0:
                raise ValueError(f"{name} must be a finite nonnegative number: {v!r}")
        self.D1, self.beta, self.Dmax, self.lam = float(D1), float(beta), float(Dmax), float(lam)
        self.now = 0
        self.free = self.cap
        self.waiting: list[Job] = []
        self.running: list[Job] = []
        self.pending: list[Job] = []
        self.jobs: dict[str, Job] = {}
        self.trace: list[tuple[int, str, str]] = []
        self.plans: list[tuple[int, Plan]] = []
        self._pi = 0

        for rs in initial_running:
            _check_int("running gpu", rs.gpu, 1)
            _check_int("running timeout", rs.timeout, 1)
            _check_int("running start", rs.start, 0)
            if rs.start != 0:
                raise ValueError("initial running jobs must start at t=0")
            if rs.gpu > self.cap:
                raise ValueError(f"running job {rs.id!r} needs more than capacity")
            act = rs.actual if rs.actual is not None else rs.timeout
            _check_int("running actual", act, 1)
            if rs.id in self.jobs:
                raise ValueError(f"duplicate id: {rs.id!r}")
            j = Job(rs.id, 0, rs.gpu, rs.timeout, act, -1, state="running",
                    start=0, hard_finish=rs.timeout,
                    finish=min(act, rs.timeout))
            self.jobs[j.id] = j
            self.running.append(j)
            self.free -= j.gpu
            self.trace.append((0, "running", f"{j.id} g={j.gpu} hard={j.hard_finish}"))

        for seq, sp in enumerate(specs):
            _check_int("arrival", sp.arrival, 0)
            _check_int("gpu", sp.gpu, 1)
            _check_int("timeout", sp.timeout, 1)
            act = sp.actual if sp.actual is not None else sp.timeout
            _check_int("actual", act, 1)
            if not sp.id or sp.id in self.jobs:
                raise ValueError(f"bad/duplicate id: {sp.id!r}")
            if sp.gpu > self.cap:
                raise ValueError(f"job {sp.id!r} needs {sp.gpu} > capacity {self.cap}")
            j = Job(sp.id, sp.arrival, sp.gpu, sp.timeout, act, seq)
            self.jobs[j.id] = j
            self.pending.append(j)
        self.pending.sort(key=lambda j: j.key)

    def job(self, jid: str) -> Job:
        return self.jobs[jid]

    def budget_for(self, gpu: int) -> float:
        return budget(gpu, self.D1, self.beta, self.Dmax)

    def running_blocks(self) -> list[Block]:
        out = []
        for j in self.running:
            assert j.hard_finish is not None
            if j.hard_finish > self.now:
                out.append(Block(j.id, j.gpu, max(self.now, j.start or 0), j.hard_finish))
        return out

    def _log(self, kind: str, text: str) -> None:
        self.trace.append((self.now, kind, text))

    def admit_due(self) -> None:
        due = []
        while self._pi < len(self.pending) and self.pending[self._pi].arrival == self.now:
            due.append(self.pending[self._pi])
            self._pi += 1
        for j in due:
            fixed = self.running_blocks()
            lower = self.now
            for old in self.waiting:
                st = old.planned_start if old.planned_start is not None else old.b
                assert st is not None
                if st < self.now:
                    raise ScheduleError(
                        f"stale plan at t={self.now}: waiting {old.id} planned at {st}")
                fixed.append(Block(old.id, old.gpu, st, st + old.timeout))
                lower = max(lower, st)
            release = max(j.arrival, self.now, lower)
            b = earliest_start(j.gpu, j.timeout, release, fixed, self.cap)
            L = b + self.budget_for(j.gpu)
            j.b, j.L, j.admitted_at = b, L, self.now
            self.waiting.append(j)
            self._log("admit", f"{j.id} g={j.gpu} p={j.timeout} b={b} "
                               f"L={L:g} budget={self.budget_for(j.gpu):g}")

    def _complete_due(self) -> None:
        for j in list(self.running):
            if j.finish != self.now:
                continue
            self.running.remove(j)
            self.free += j.gpu
            j.state = "done"
            assert j.start is not None and j.hard_finish is not None
            kind = "timeout" if j.actual > j.timeout else "finish"
            self._log(kind, f"{j.id} at {self.now} (hard finish {j.hard_finish})")

    def _start(self, j: Job) -> None:
        if j.gpu > self.free:
            raise ScheduleError(f"dispatch {j.id} needs {j.gpu}, free={self.free}, t={self.now}")
        assert j.state == "waiting"
        self.waiting.remove(j)
        j.state = "running"
        j.start = self.now
        j.hard_finish = self.now + j.timeout
        j.finish = self.now + min(j.actual, j.timeout)
        j.planned_start = self.now
        self.free -= j.gpu
        self.running.append(j)
        self._log("start", f"{j.id} g={j.gpu} b={j.b} L={j.L:g}")

    def replan(self) -> None:
        if not self.waiting:
            return
        running = self.running_blocks()
        best = schedule_or_raise(self.now, self.cap, running, self.waiting, self.lam)
        for j in self.waiting:
            j.planned_start = best.starts[j.id]
        self.plans.append((self.now, best))
        self._log("plan", f"order={best.order} starts={best.starts} "
                          f"Cmax={best.cmax} delay={best.delay:g} J={best.objective:g}")

    def dispatch_due(self) -> None:
        while True:
            due = [j for j in self.waiting
                   if j.planned_start is not None and j.planned_start <= self.now]
            if not due:
                return
            due.sort(key=lambda j: (j.planned_start, j.key))
            j = due[0]
            if j.planned_start != self.now:
                raise ScheduleError(
                    f"stale planned start {j.planned_start} for {j.id} at t={self.now}")
            self._start(j)

    def _next_event(self) -> Optional[int]:
        times = []
        if self._pi < len(self.pending):
            times.append(self.pending[self._pi].arrival)
        times.extend(j.finish for j in self.running if j.finish is not None)
        for j in self.waiting:
            if j.planned_start is None or j.planned_start < self.now:
                raise ScheduleError(f"bad planned start for {j.id} at t={self.now}")
            if j.planned_start > self.now:
                times.append(j.planned_start)
        future = [t for t in times if t > self.now]
        return min(future) if future else None

    def run(self) -> "Sim":
        self.now = 0
        self.admit_due()
        while True:
            self.replan()
            self.dispatch_due()
            if all(j.state == "done" for j in self.jobs.values()):
                break
            nxt = self._next_event()
            if nxt is None:
                raise ScheduleError(f"deadlock at t={self.now}: waiting jobs cannot advance")
            if nxt <= self.now:
                raise ScheduleError(f"non-advancing event {nxt} at t={self.now}")
            self.now = nxt
            self._complete_due()
            self.admit_due()
        return self

    @property
    def makespan(self) -> int:
        return max((j.finish for j in self.jobs.values() if j.finish is not None),
                   default=0)


def assert_run(run: Sim) -> None:
    for j in run.jobs.values():
        assert j.state == "done", f"{j.id} not done"
        assert j.start is not None and j.finish is not None
        assert j.finish == j.start + min(j.actual, j.timeout), j.id
        if j.b is not None:
            assert j.start >= j.arrival, f"pre-arrival start: {j.id}"
            assert j.L is not None and j.start <= j.L + EPS, f"L exceeded: {j.id}"
            assert abs(j.L - (j.b + run.budget_for(j.gpu))) < EPS, f"budget changed: {j.id}"
    blocks = [Block(j.id, j.gpu, j.start, j.finish)  # type: ignore[arg-type]
              for j in run.jobs.values() if j.gpu > 0]
    assert capacity_ok(blocks, run.cap), "capacity exceeded in realized schedule"
    for t, p in run.plans:
        assert set(p.starts) <= set(run.jobs)
        for jid, s in p.starts.items():
            j = run.job(jid)
            assert s >= t and j.L is not None and s <= j.L + EPS, f"bad planned {jid}"
        assert p.cmax >= max([t] + [s + run.job(jid).timeout
                                   for jid, s in p.starts.items()])


def _all_nondominated(plans: list[Plan]) -> list[Plan]:
    points = sorted(plans, key=lambda p: (p.cmax, p.delay, p.objective))
    out: list[Plan] = []
    for p in points:
        dominated = any(q.cmax <= p.cmax and q.delay <= p.delay + EPS
                        and (q.cmax < p.cmax or q.delay < p.delay - EPS)
                        for q in points)
        if not dominated:
            if not any(abs(p.cmax - q.cmax) < EPS and abs(p.delay - q.delay) < EPS
                       for q in out):
                out.append(p)
    return out


def grid_oracle(now: int, cap: int, running: list[Block],
                waiting: list[Job], lam: float,
                max_combos: int = 2_000_000) -> list[Plan]:
    """Truly exhaustive integer-start grid oracle for tiny cases only."""
    if not waiting:
        return []
    ranges = []
    combos = 1
    for j in waiting:
        assert j.L is not None
        if j.L < now:
            return []
        hi = int(math.floor(j.L + EPS))
        r = range(now, hi + 1)
        combos *= len(r)
        if combos > max_combos:
            raise ValueError("grid oracle case too large")
        ranges.append(r)
    base_cmax = max([now] + [b.finish for b in running])
    plans: list[Plan] = []
    for starts_tuple in product(*ranges):
        starts = {j.id: s for j, s in zip(waiting, starts_tuple)}
        blocks = list(running) + [Block(j.id, j.gpu, starts[j.id],
                                        starts[j.id] + j.timeout) for j in waiting]
        if not capacity_ok(blocks, cap):
            continue
        cmax = max([base_cmax] + [b.finish for b in blocks])
        delay = sum(j.gpu * max(0, starts[j.id] - j.b)  # type: ignore[operator]
                    for j in waiting)
        order = tuple(j.id for j in sorted(waiting, key=lambda x: (starts[x.id], x.key)))
        plans.append(Plan(order, starts, cmax, float(delay),
                          cmax + lam * float(delay)))
    return plans


# ------------------------------- demos ------------------------------------

def _fmt_plan(p: Plan) -> str:
    return f"order={p.order} starts={p.starts} Cmax={p.cmax} delay={p.delay:g} J={p.objective:g}"


def _gap_sim(lam: float, Dmax: float = 10.0) -> Sim:
    return Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 10, 10)),
               initial_running=(RunningSpec("R", 2, 5, 5),),
               Dmax=Dmax, lam=lam)


def demo_gap() -> None:
    print("=== 1) analytic 5-unit gap: B may cross A only inside A's budget ===")
    print("R runs on 2 GPUs t=0..5 (hard limit). FIFO admits A(4 GPUs,p=10) at b=5, "
          "B(2 GPUs,p=10) at b=15.")
    for lam in (0.1, 0.5):
        sim = _gap_sim(lam)
        sim.admit_due()
        initial = choose_plan(0, 4, sim.running_blocks(), sim.waiting, lam)
        assert initial is not None
        run = _gap_sim(lam).run()
        print(f"\nlambda={lam:g}: initial budget A b={run.job('A').b} L={run.job('A').L:g}, "
              f"B b={run.job('B').b} L={run.job('B').L:g}")
        print("  first plan:", _fmt_plan(initial))
        print(f"  realized: A={run.job('A').start}..{run.job('A').finish}, "
              f"B={run.job('B').start}..{run.job('B').finish}, "
              f"actual makespan={run.makespan}")
    print("\nB-first has raw makespan 20 but weighted delay 4*(10-5)=20; "
          "A-first has makespan 25, delay 0.")
    print("J(B-first)=20+lambda*20, J(A-first)=25.  Thus lambda=.1 picks B-first, "
          "lambda=.5 keeps A-first, although A's budget allows both.")


def demo_budget_limits() -> None:
    print("\n=== 2) budget limits: rejection is not just about the queue head ===")
    tight = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 10, 10)),
                initial_running=(RunningSpec("R", 2, 5, 5),),
                Dmax=4.0, lam=0.1).run()
    gen = _gap_sim(0.1).run()
    print(f"tight budget Dmax=4: A b={tight.job('A').b} L={tight.job('A').L:g}; "
          f"realized A={tight.job('A').start}, B={tight.job('B').start}, "
          f"makespan={tight.makespan}")
    print(f"generous budget: B-first wins, A starts at {gen.job('A').start}, "
          f"makespan={gen.makespan}; with Dmax=4 A-first is forced: "
          f"A={tight.job('A').start}, B={tight.job('B').start}.")
    long_b = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 20, 20)),
                 initial_running=(RunningSpec("R", 2, 5, 5),), lam=0.1).run()
    print(f"long B timeout=20: A L={long_b.job('A').L:g}, realized A="
          f"{long_b.job('A').start}, B={long_b.job('B').start}; B-first would put A at 20 "
          f"> L, so no bypass.")

    sim = Sim(4, (Spec("A", 0, 3, 1, 1), Spec("C", 0, 1, 1, 1),
                  Spec("B", 0, 2, 8, 8)), lam=0.1)
    sim.admit_due()
    raw, violations = place_order(("B", "A", "C"), 0, 4, sim.running_blocks(),
                                  {j.id: j for j in sim.waiting}, enforce_budget=False)
    chosen = choose_plan(0, 4, sim.running_blocks(), sim.waiting, 0.1)
    assert chosen is not None
    print("all-earlier check: A b=%d L=%.3g, C b=%d L=%.3g, B b=%d L=%.3g" %
          (sim.job("A").b, sim.job("A").L, sim.job("C").b,
           sim.job("C").L, sim.job("B").b, sim.job("B").L))
    print(f"  raw B-first starts={raw}; violations={[(i, s, round(L, 3)) for i, s, L in violations]}")
    print(f"  chosen valid plan: {_fmt_plan(chosen)}")
    print("  The raw plan would also be invalid for non-head C, not only head A.")


def demo_idle() -> None:
    print("\n=== 3) four idle GPUs: equal Cmax, positive lambda keeps FIFO A first ===")
    sim = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 1, 1)), lam=0.5).run()
    print(f"A b={sim.job('A').b} L={sim.job('A').L:g}, B b={sim.job('B').b} "
          f"L={sim.job('B').L:g}; realized A={sim.job('A').start}, "
          f"B={sim.job('B').start}, makespan={sim.makespan}.")
    print("A-first: Cmax 11, delay 0; B-first: Cmax 11, delay 4*1=4, so A starts first.")
    late = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 1, 2, 1, 1)), lam=0.5).run()
    print(f"B arrives at t=1: A is already running at {late.job('A').start} and cannot "
          f"be reordered; B starts at {late.job('B').start}. A b/L stay "
          f"{late.job('A').b}/{late.job('A').L:g}.")


def demo_events() -> None:
    print("\n=== 4) event trace: early completion + later arrival, immutable anchors ===")
    sim = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 10, 10),
                  Spec("C", 3, 2, 4, 4)),
              initial_running=(RunningSpec("R", 2, 5, 2),), lam=0.5).run()
    old = {jid: (sim.job(jid).b, sim.job(jid).L) for jid in ("A", "B")}
    for t, kind, text in sim.trace:
        print(f"{t:>3} {kind:<8} {text}")
    print(f"anchors after run: A b/L={old['A']}, B b/L={old['B']}; "
          f"current A={sim.job('A').b}/{sim.job('A').L:g}, "
          f"B={sim.job('B').b}/{sim.job('B').L:g}")
    print("R's early completion at t=2 pulls A from its b=5 baseline to 2; B is then "
          "replanned earlier within its saved L. B arrived earlier and C's dynamic "
          "admission baseline is appended after old planned starts. None of the old "
          "b/L values are reset.")


def demo_timeout_and_clairvoyance() -> None:
    print("\n=== 5) hard timeout and no clairvoyance in decisions ===")
    timed = Sim(2, (Spec("X", 0, 2, 5, 30),), lam=0.5).run()
    print(f"X timeout=5, hidden actual=30: starts {timed.job('X').start}, ends "
          f"{timed.job('X').finish} (hard timeout), freeing GPUs only then.")
    a = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 10, 10)),
            initial_running=(RunningSpec("R", 2, 10, 3),), lam=0.5).run()
    b = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 10, 10)),
            initial_running=(RunningSpec("R", 2, 10, 5),), lam=0.5).run()
    cutoff = min(3, 5)
    prefix_a = [e for e in a.trace if e[0] < cutoff]
    prefix_b = [e for e in b.trace if e[0] < cutoff]
    assert prefix_a == prefix_b
    print("hidden R actuals 3 vs 5: decision trace is identical for t<3; the first "
          "observable completion is the only divergence. The planner always reserved "
          "R until its hard limit 10.")
    t20 = Sim(2, (Spec("Y", 0, 2, 10, 20),), lam=0.5).run()
    t30 = Sim(2, (Spec("Y", 0, 2, 10, 30),), lam=0.5).run()
    assert t20.trace == t30.trace and t20.job("Y").finish == t30.job("Y").finish == 10
    print("hidden actuals 20 vs 30 with timeout=10 produce identical traces; both end at 10.")


def demo_nondominated() -> None:
    print("\n=== 7) enumerated nondominated (Cmax, weighted extra delay) alternatives ===")
    sim = _gap_sim(0.5)
    sim.admit_due()
    plans = enumerate_plans(0, 4, sim.running_blocks(), sim.waiting, 0.5)
    print("  (J column uses lambda=0.5; Pareto pairs are Cmax and weighted delay.)")
    for p in _all_nondominated(plans):
        print(" ", _fmt_plan(p))
    print("Search limitation: all waiting-queue permutations with earliest feasible "
          "placement and nondecreasing starts; only integer starts are enumerated. "
          "This is a finite static sample, not a proof of a global online Pareto guarantee.")


# ------------------------------- checks -----------------------------------

def check_analytic_gap() -> None:
    low = _gap_sim(0.1).run()
    high = _gap_sim(0.5).run()
    for r in (low, high):
        assert_run(r)
    assert (low.job("A").b, low.job("B").b) == (5, 15)
    assert (low.job("A").start, low.job("B").start, low.makespan) == (10, 0, 20)
    assert (high.job("A").start, high.job("B").start, high.makespan) == (5, 15, 25)
    assert low.plans[0][1].objective == 22 and high.plans[0][1].objective == 25
    assert high.plans[0][1].delay == 0 and low.plans[0][1].delay == 20
    print("ok - analytic gap: lambda=.1 chooses B-first (J=22, Cmax=20); "
          "lambda=.5 keeps A-first (J=25, Cmax=25)")


def check_budget_limits() -> None:
    tight = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 10, 10)),
                initial_running=(RunningSpec("R", 2, 5, 5),),
                Dmax=4.0, lam=0.1).run()
    assert_run(tight)
    assert tight.job("A").L == 9 and tight.job("A").start == 5
    assert tight.job("B").start == 15 and tight.makespan == 25
    long_b = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 20, 20)),
                 initial_running=(RunningSpec("R", 2, 5, 5),), lam=0.1).run()
    assert_run(long_b)
    assert long_b.job("A").start == 5 and long_b.job("B").start == 15

    sim = Sim(4, (Spec("A", 0, 3, 1, 1), Spec("C", 0, 1, 1, 1),
                  Spec("B", 0, 2, 8, 8)), lam=0.1)
    sim.admit_due()
    jobs = {j.id: j for j in sim.waiting}
    raw, violations = place_order(("B", "A", "C"), 0, 4, sim.running_blocks(),
                                  jobs, enforce_budget=False)
    assert raw["B"] == 0 and raw["A"] == 8 and raw["C"] == 8
    assert [v[0] for v in violations] == ["C"], violations
    assert sim.job("A").L > 8 and sim.job("C").L < 8
    chosen = choose_plan(0, 4, sim.running_blocks(), sim.waiting, 0.1)
    assert chosen is not None and chosen.starts["B"] > 0
    print("ok - tight Dmax and long B timeout disallow better raw makespan; "
          "non-head C budget also blocks B-first")


def check_idle() -> None:
    r = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 1, 1)), lam=0.5).run()
    assert_run(r)
    assert (r.job("A").start, r.job("B").start, r.makespan) == (0, 10, 11)
    late = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 1, 2, 1, 1)), lam=0.5).run()
    assert_run(late)
    assert late.job("A").start == 0 and late.job("B").start == 10
    assert late.job("A").b == 0 and late.job("A").L == 10
    print("ok - idle 4 GPUs starts A (equal Cmax, no extra penalty); later B cannot reorder A")


def check_events() -> None:
    sim = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 10, 10),
                  Spec("C", 3, 2, 4, 4)),
              initial_running=(RunningSpec("R", 2, 5, 2),), lam=0.5).run()
    assert_run(sim)
    a, b, c = sim.job("A"), sim.job("B"), sim.job("C")
    assert (a.b, b.b, c.b) == (5, 15, 12)
    assert (a.L, b.L, c.L) == (15, 22.5, 19.5)
    assert (a.start, b.start, c.start) == (2, 12, 12)
    assert sim.makespan == 22
    assert any(t == 2 and k == "finish" and "R" in text for t, k, text in sim.trace)
    assert any(t == 3 and k == "admit" and "C" in text for t, k, text in sim.trace)
    print("ok - early release moves A earlier, later C keeps old b/L, running A immutable")


def check_timeout_no_clairvoyance() -> None:
    timed = Sim(2, (Spec("X", 0, 2, 5, 30),), lam=0.5).run()
    assert_run(timed)
    assert timed.job("X").finish == 5
    t20 = Sim(2, (Spec("Y", 0, 2, 10, 20),), lam=0.5).run()
    t30 = Sim(2, (Spec("Y", 0, 2, 10, 30),), lam=0.5).run()
    assert t20.trace == t30.trace and t20.makespan == t30.makespan == 10
    a = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 10, 10)),
            initial_running=(RunningSpec("R", 2, 10, 3),), lam=0.5).run()
    b = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 10, 10)),
            initial_running=(RunningSpec("R", 2, 10, 5),), lam=0.5).run()
    cutoff = 3
    assert [e for e in a.trace if e[0] < cutoff] == [e for e in b.trace if e[0] < cutoff]
    print("ok - timeout ends at p; hidden durations do not alter pre-observation decisions")


def check_grid_oracle() -> None:
    sim = _gap_sim(0.1)
    sim.admit_due()
    enum = enumerate_plans(0, 4, sim.running_blocks(), sim.waiting, 0.1)
    grid = grid_oracle(0, 4, sim.running_blocks(), sim.waiting, 0.1)
    assert enum and grid
    assert abs(min(p.objective for p in enum) - min(p.objective for p in grid)) < EPS
    assert (min(p.cmax for p in enum), min(p.cmax for p in grid)) == (20, 20)
    pe = {(p.cmax, p.delay) for p in _all_nondominated(enum)}
    pg = {(p.cmax, p.delay) for p in _all_nondominated(grid)}
    assert pe == {(20, 20.0), (25, 0.0)}
    assert pe == pg, (pe, pg)
    idle = Sim(4, (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 1, 1)), lam=0.5)
    idle.admit_due()
    eg = enumerate_plans(0, 4, idle.running_blocks(), idle.waiting, 0.5)
    gg = grid_oracle(0, 4, idle.running_blocks(), idle.waiting, 0.5)
    assert min(p.objective for p in eg) == min(p.objective for p in gg) == 11
    print("ok - integer-grid oracle agrees with enumerated best and tiny Pareto set")


def check_random_invariants() -> None:
    rng = random.Random(20240517)
    for _ in range(25):
        cap = rng.randint(2, 5)
        specs = tuple(Spec(f"j{i}", rng.randint(0, 6), rng.randint(1, cap),
                           rng.randint(1, 5), rng.randint(1, 7))
                      for i in range(rng.randint(1, 6)))
        r = Sim(cap, specs, D1=20.0, Dmax=30.0, lam=0.3).run()
        assert_run(r)
        for j in r.jobs.values():
            assert j.start is not None and j.start >= j.arrival
            assert j.finish == j.start + min(j.actual, j.timeout)
    print("ok - seeded random sweep: capacity, arrivals, budgets, timeout, completion")


def check_invalid_and_diagnostic() -> None:
    bad_sims = [
        lambda: Sim(0, ()),
        lambda: Sim(2, (Spec("a", 0, 3, 1),)),
        lambda: Sim(2, (Spec("a", -1, 1, 1),)),
        lambda: Sim(2, (Spec("a", 0, 1, 0),)),
        lambda: Sim(2, (Spec("a", 0, 1, 1, 0),)),
        lambda: Sim(2, (Spec("a", 0, 1, 1), Spec("a", 1, 1, 1))),
        lambda: Sim(2, (Spec("a", 0, 1, 1),), D1=-1),
        lambda: Sim(2, (Spec("a", 0, 1, 1),), beta=float("nan")),
        lambda: Sim(2, (Spec("a", 0, 1, 1),), Dmax=-1),
        lambda: Sim(2, (Spec("a", 0, 1, 1),), lam=-1),
    ]
    for make in bad_sims:
        try:
            make()
        except ValueError:
            pass
        else:
            raise AssertionError(f"invalid config accepted: {make}")
    now = 5
    run = [Block("R", 2, 5, 10)]
    j = Job("A", 5, 2, 2, 2, 0, b=5, L=6.0)
    try:
        schedule_or_raise(now, 2, run, [j], 0.5)
    except ScheduleError as exc:
        msg = str(exc)
        assert "infeasible" in msg and "NOT extended" in msg and "A g=2" in msg
    else:
        raise AssertionError("infeasible constrained plan did not diagnose")
    assert j.L == 6.0 and j.b == 5
    print("ok - invalid sizes/times/budgets rejected; infeasible replan diagnosed without extension")


def check_capacity_no_early() -> None:
    specs = (Spec("A", 2, 2, 3, 5), Spec("B", 2, 2, 3, 1),
             Spec("C", 3, 1, 2, 2))
    r = Sim(4, specs, lam=0.5).run()
    assert_run(r)
    assert all(r.job(s.id).start >= s.arrival for s in specs)
    assert capacity_ok([Block(j.id, j.gpu, j.start, j.finish)  # type: ignore[arg-type]
                        for j in r.jobs.values()], 4)
    print("ok - no pre-arrival starts, capacity respected, finite completion")


def run_demo() -> None:
    demo_gap()
    demo_budget_limits()
    demo_idle()
    demo_events()
    demo_timeout_and_clairvoyance()
    demo_nondominated()
    print("\nLimitations: finite toy, known hard timeouts only; unknown-limit running "
          "jobs have no finite ETA in this model. Candidate enumeration is limited, "
          "and no online Pareto guarantee is claimed.")


def run_checks() -> None:
    check_analytic_gap()
    check_budget_limits()
    check_idle()
    check_events()
    check_timeout_no_clairvoyance()
    check_grid_oracle()
    check_random_invariants()
    check_invalid_and_diagnostic()
    check_capacity_no_early()
    print("all checks passed")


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
