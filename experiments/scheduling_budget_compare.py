#!/usr/bin/env python3
"""Paired strict-FIFO vs budget-policy comparison on the fixed 1000 cases.

The workload corpus is regenerated exactly from
experiments/scheduling_budget_stress.py using the same master seed and indices.
Each case is generated once and the identical Spec/RunningSpec objects are fed
to both policies.

Baseline: STRICT GPU FIFO by (arrival, input order).  Start as many heads as fit
at the current event; if the head cannot fit, no later job may pass.  No delay
budgets, optimizer admission reference, future arrival, or future actual
duration is used by the FIFO baseline.

Metrics use realized intervals only:
  T      = max(finish) - 0
  busy   = sum(gpu_i * (finish_i - start_i))
  idle   = 1 - busy / (G * T)
Script CPU time is reported separately and is NOT part of simulated T.

Usage:
  python3 -B experiments/scheduling_budget_compare.py \
    --count 1000 --seed 20261207 \
    --output experiments/results/scheduling_budget_vs_fifo_1000.json \
    --csv experiments/results/scheduling_budget_vs_fifo_1000.csv

Replay one case:
  python3 -B experiments/scheduling_budget_compare.py --case-index 137 --seed 20261207
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
import argparse
import csv
import json
import os
import statistics
import sys
import time
import traceback
from typing import Any, Optional

from scheduling_budget import RunningSpec, Sim, Spec
from scheduling_budget_stress import MASTER_SEED, make_case

EPS = 1e-9
RESULT_DIR = os.path.join(os.path.dirname(__file__), "results")


class ComparisonError(RuntimeError):
    pass


def _require(ok: bool, msg: str) -> None:
    if not ok:
        raise ComparisonError(msg)


def _duration(actual: int, timeout: int) -> int:
    return min(actual, timeout)


def sweep_capacity(intervals: list[tuple[int, int, int, str]], cap: int) -> None:
    """Independent half-open event sweep for realized intervals."""
    events: dict[int, list[tuple[int, str]]] = {}
    for start, finish, gpu, jid in intervals:
        _require(finish > start, f"nonpositive interval for {jid}: {start}..{finish}")
        _require(gpu > 0, f"nonpositive gpu for {jid}")
        events.setdefault(start, []).append((gpu, jid))
        events.setdefault(finish, []).append((-gpu, jid))
    used = 0
    for t in sorted(events):
        for delta, jid in sorted(events[t], key=lambda x: (x[0] > 0, x[1])):
            used += delta
            _require(used >= 0, f"negative occupancy at t={t} by {jid}")
            _require(used <= cap, f"capacity {cap} exceeded at t={t} by {jid}: {used}")


@dataclass(frozen=True)
class Rec:
    id: str
    arrival: int
    gpu: int
    timeout: int
    actual: int
    start: int
    finish: int


@dataclass
class FJob:
    id: str
    arrival: int
    gpu: int
    timeout: int
    actual: int
    seq: int
    state: str = "pending"
    start: Optional[int] = None
    finish: Optional[int] = None

    @property
    def key(self) -> tuple[int, int]:
        return (self.arrival, self.seq)


@dataclass
class Realized:
    policy: str
    recs: list[Rec]
    T: int
    busy: int
    idle: float
    trace: list[tuple[int, str, str]]
    start_order: list[str]
    plans: int = 0


def _realized(policy: str, cap: int, recs: list[Rec],
              trace: list[tuple[int, str, str]],
              start_order: list[str], plans: int = 0) -> Realized:
    if not recs:
        return Realized(policy, recs, 0, 0, 0.0, trace, start_order, plans)
    T = max(r.finish for r in recs)
    busy = sum(r.gpu * (r.finish - r.start) for r in recs)
    idle = 1.0 - busy / (cap * T)
    return Realized(policy, recs, T, busy, idle, trace, start_order, plans)


def fifo_schedule(cap: int, specs: tuple[Spec, ...],
                  initial_running: tuple[RunningSpec, ...]) -> Realized:
    """Independent STRICT FIFO discrete-event simulator."""
    pending: list[FJob] = []
    for seq, sp in enumerate(specs):
        actual = sp.actual if sp.actual is not None else sp.timeout
        pending.append(FJob(sp.id, sp.arrival, sp.gpu, sp.timeout, actual, seq))
    pending.sort(key=lambda j: j.key)

    running: list[FJob] = []
    all_jobs: dict[str, FJob] = {}
    for k, rs in enumerate(initial_running):
        actual = rs.actual if rs.actual is not None else rs.timeout
        j = FJob(rs.id, 0, rs.gpu, rs.timeout, actual, -1 - k,
                 state="running", start=0, finish=_duration(actual, rs.timeout))
        running.append(j)
        all_jobs[j.id] = j
    for j in pending:
        _require(j.id not in all_jobs, f"duplicate id in FIFO workload: {j.id}")
        all_jobs[j.id] = j

    free = cap - sum(j.gpu for j in running)
    _require(free >= 0, "initial running jobs exceed capacity")
    waiting: list[FJob] = []
    pi = 0
    now = 0
    trace: list[tuple[int, str, str]] = []
    start_order: list[str] = []
    for j in running:
        trace.append((0, "running", f"{j.id} g={j.gpu} hard={j.timeout}"))

    while True:
        # 1) complete/release at this event
        for j in list(running):
            if j.finish == now:
                running.remove(j)
                free += j.gpu
                j.state = "done"
                kind = "timeout" if j.actual > j.timeout else "finish"
                trace.append((now, kind, f"{j.id} at {now}"))

        # 2) admit simultaneous arrivals in FIFO order
        while pi < len(pending) and pending[pi].arrival == now:
            j = pending[pi]
            pi += 1
            j.state = "waiting"
            waiting.append(j)
            trace.append((now, "admit", f"{j.id} g={j.gpu} p={j.timeout}"))

        # 3) strict head-of-line dispatch: a later job can never pass a blocked head
        while waiting:
            j = waiting[0]
            if j.gpu > free:
                break
            waiting.pop(0)
            j.state = "running"
            j.start = now
            j.finish = now + _duration(j.actual, j.timeout)
            free -= j.gpu
            running.append(j)
            start_order.append(j.id)
            trace.append((now, "start", f"{j.id} g={j.gpu}"))

        if all(j.state == "done" for j in all_jobs.values()):
            break

        times = []
        if pi < len(pending):
            times.append(pending[pi].arrival)
        times.extend(j.finish for j in running if j.finish is not None)
        future = [t for t in times if t > now]
        if not future:
            raise ComparisonError(
                f"FIFO deadlock at t={now}: waiting={[j.id for j in waiting]}")
        nxt = min(future)
        _require(nxt > now, f"non-advancing FIFO event {nxt} at t={now}")
        now = nxt

    recs = [Rec(j.id, j.arrival, j.gpu, j.timeout, j.actual,
                j.start if j.start is not None else 0,
                j.finish if j.finish is not None else 0)
            for j in all_jobs.values()]
    return _realized("fifo", cap, recs, trace, start_order)


def budget_schedule(case: Any) -> Realized:
    sim = Sim(case.cap, case.specs, initial_running=case.initial_running,
              D1=case.D1, beta=case.beta, Dmax=case.Dmax, lam=case.lam).run()
    recs = [Rec(j.id, j.arrival, j.gpu, j.timeout, j.actual,
                j.start if j.start is not None else 0,
                j.finish if j.finish is not None else 0)
            for j in sim.jobs.values()]
    return _realized("budget", case.cap, recs, sim.trace, [], len(sim.plans))


def check_realized(real: Realized, case: Any, require_fifo_order: bool) -> None:
    expected: dict[str, tuple[int, int, int]] = {}
    for sp in case.specs:
        actual = sp.actual if sp.actual is not None else sp.timeout
        expected[sp.id] = (sp.arrival, sp.gpu, _duration(actual, sp.timeout))
    for rs in case.initial_running:
        actual = rs.actual if rs.actual is not None else rs.timeout
        expected[rs.id] = (0, rs.gpu, _duration(actual, rs.timeout))

    ids = [r.id for r in real.recs]
    _require(len(ids) == len(set(ids)), f"{real.policy}: duplicate realized ids")
    _require(set(ids) == set(expected),
             f"{real.policy}: missing/extra jobs: {set(ids) ^ set(expected)}")

    intervals = []
    busy_expected = 0
    for r in real.recs:
        arrival, gpu, duration = expected[r.id]
        _require(r.arrival == arrival, f"{real.policy}: arrival changed for {r.id}")
        _require(r.gpu == gpu, f"{real.policy}: gpu changed for {r.id}")
        _require(r.start >= r.arrival, f"{real.policy}: pre-arrival start {r.id}")
        _require(r.finish == r.start + duration,
                 f"{real.policy}: bad duration for {r.id}: "
                 f"{r.start}..{r.finish}, expected {duration}")
        intervals.append((r.start, r.finish, r.gpu, r.id))
        busy_expected += r.gpu * duration

    sweep_capacity(intervals, case.cap)
    _require(real.busy == busy_expected,
             f"{real.policy}: busy {real.busy} != {busy_expected}")
    T = max(r.finish for r in real.recs)
    _require(real.T == T, f"{real.policy}: T {real.T} != {T}")
    _require(abs(real.idle - (1.0 - real.busy / (case.cap * T))) < EPS,
             f"{real.policy}: idle mismatch")

    if require_fifo_order:
        expected_order = [sp.id for sp in sorted(
            case.specs, key=lambda s: (s.arrival, case.specs.index(s)))]
        _require(real.start_order == expected_order,
                 f"FIFO dispatch order differs: {real.start_order} vs {expected_order}")


def _duration_map(real: Realized) -> dict[str, int]:
    return {r.id: r.finish - r.start for r in real.recs}


def _timeout_flags(real: Realized) -> dict[str, bool]:
    return {r.id: r.actual > r.timeout for r in real.recs}


def compare_case(case: Any) -> dict[str, Any]:
    fifo = fifo_schedule(case.cap, case.specs, case.initial_running)
    budget = budget_schedule(case)
    check_realized(fifo, case, require_fifo_order=True)
    check_realized(budget, case, require_fifo_order=False)

    _require(fifo.busy == budget.busy,
             "busy GPU-card-time changed between policies: "
             f"{fifo.busy} vs {budget.busy}")
    _require(_duration_map(fifo) == _duration_map(budget),
             "per-job durations/timeout outcomes changed between policies")
    _require(_timeout_flags(fifo) == _timeout_flags(budget),
             "timeout outcomes changed between policies")

    delta = budget.T - fifo.T  # positive => budget is slower
    return {
        "status": "pass",
        "index": case.index,
        "seed": case.seed,
        "cap": case.cap,
        "pending_n": len(case.specs),
        "initial_running_n": len(case.initial_running),
        "arrival_mode": case.tags["arrival_mode"],
        "lambda": case.lam,
        "has_4gpu_request": any(sp.gpu == 4 for sp in case.specs),
        "fifo_T": fifo.T,
        "budget_T": budget.T,
        "delta_T_budget_minus_fifo": delta,
        "T_reduction_pct": (fifo.T - budget.T) / fifo.T * 100.0,
        "fifo_idle": fifo.idle,
        "budget_idle": budget.idle,
        "idle_pp_diff_budget_minus_fifo": (budget.idle - fifo.idle) * 100.0,
        "busy": fifo.busy,
        "fifo_busy": fifo.busy,
        "budget_busy": budget.busy,
        "fifo_timeout_jobs": sum(_timeout_flags(fifo).values()),
        "budget_timeout_jobs": sum(_timeout_flags(budget).values()),
        "budget_plans": budget.plans,
        "workload": case.workload(),
        "fifo_records": [r.__dict__ for r in fifo.recs],
        "budget_records": [r.__dict__ for r in budget.recs],
        "fifo_trace": fifo.trace,
        "budget_trace": budget.trace,
    }


def summarize(rows: list[dict[str, Any]]) -> dict[str, Any]:
    if not rows:
        return {"n": 0}
    fifo_T = [r["fifo_T"] for r in rows]
    budget_T = [r["budget_T"] for r in rows]
    fifo_sum = sum(fifo_T)
    budget_sum = sum(budget_T)
    deltas = [f - b for f, b in zip(fifo_T, budget_T)]  # positive = budget faster
    pcts = [(f - b) / f * 100.0 for f, b in zip(fifo_T, budget_T)]
    fifo_idle = [r["fifo_idle"] for r in rows]
    budget_idle = [r["budget_idle"] for r in rows]
    fifo_capacity_time = sum(r["cap"] * r["fifo_T"] for r in rows)
    budget_capacity_time = sum(r["cap"] * r["budget_T"] for r in rows)
    fifo_idle_time = sum(r["cap"] * r["fifo_T"] - r["busy"] for r in rows)
    budget_idle_time = sum(r["cap"] * r["budget_T"] - r["busy"] for r in rows)
    fifo_pooled = fifo_idle_time / fifo_capacity_time
    budget_pooled = budget_idle_time / budget_capacity_time
    fifo_mean = statistics.fmean(fifo_idle)
    budget_mean = statistics.fmean(budget_idle)
    return {
        "n": len(rows),
        "fifo_T_sum": fifo_sum,
        "budget_T_sum": budget_sum,
        "fifo_T_mean": statistics.fmean(fifo_T),
        "budget_T_mean": statistics.fmean(budget_T),
        "T_reduction_pct_of_fifo_sum": (fifo_sum - budget_sum) / fifo_sum * 100.0,
        "median_per_case_T_reduction_pct": statistics.median(pcts),
        "median_delta_T_fifo_minus_budget": statistics.median(deltas),
        "budget_shorter_win": sum(b < f for b, f in zip(budget_T, fifo_T)),
        "tie": sum(b == f for b, f in zip(budget_T, fifo_T)),
        "budget_longer_loss": sum(b > f for b, f in zip(budget_T, fifo_T)),
        "busy_sum": sum(r["busy"] for r in rows),
        "fifo_capacity_time_sum": fifo_capacity_time,
        "budget_capacity_time_sum": budget_capacity_time,
        "fifo_idle_card_time_sum": fifo_idle_time,
        "budget_idle_card_time_sum": budget_idle_time,
        "fifo_idle_fraction_mean": fifo_mean,
        "budget_idle_fraction_mean": budget_mean,
        "fifo_idle_fraction_pooled": fifo_pooled,
        "budget_idle_fraction_pooled": budget_pooled,
        "idle_pp_diff_mean_budget_minus_fifo": (budget_mean - fifo_mean) * 100.0,
        "idle_pp_diff_pooled_budget_minus_fifo": (budget_pooled - fifo_pooled) * 100.0,
    }


def _groups(rows: list[dict[str, Any]]) -> dict[str, Any]:
    out: dict[str, Any] = {
        "all_1000": summarize(rows),
        "cap4_nodes": summarize([r for r in rows if r["cap"] == 4]),
        "cases_with_4gpu_request": summarize(
            [r for r in rows if r["has_4gpu_request"]]),
        "by_lambda": {},
        "by_arrival_mode": {},
    }
    for lam in sorted({r["lambda"] for r in rows}):
        out["by_lambda"][f"{lam:g}"] = summarize(
            [r for r in rows if r["lambda"] == lam])
    for mode in sorted({r["arrival_mode"] for r in rows}):
        out["by_arrival_mode"][mode] = summarize(
            [r for r in rows if r["arrival_mode"] == mode])
    return out


def verify_analytic() -> dict[str, Any]:
    specs = (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 10, 10))
    running = (RunningSpec("R", 2, 5, 5),)
    fifo = fifo_schedule(4, specs, running)
    by_id = {r.id: r for r in fifo.recs}
    _require(fifo.T == 25 and fifo.busy == 70, f"analytic FIFO T/busy: {fifo}")
    _require(abs(fifo.idle - 0.30) < EPS, f"analytic FIFO idle: {fifo.idle}")
    _require((by_id["A"].start, by_id["B"].start) == (5, 15),
             f"analytic FIFO starts: {by_id['A'].start}, {by_id['B'].start}")

    sim01 = Sim(4, specs, initial_running=running, lam=0.1).run()
    recs01 = {j.id: j for j in sim01.jobs.values()}
    T01 = sim01.makespan
    busy01 = sum(j.gpu * ((j.finish or 0) - (j.start or 0))
                 for j in sim01.jobs.values())
    idle01 = 1.0 - busy01 / (4 * T01)
    _require((T01, busy01) == (20, 70), f"analytic budget .1 T/busy: {T01}, {busy01}")
    _require(abs(idle01 - 0.125) < EPS, f"analytic budget .1 idle: {idle01}")
    _require((recs01["A"].start, recs01["B"].start) == (10, 0),
             "analytic budget .1 did not choose B-first")

    sim05 = Sim(4, specs, initial_running=running, lam=0.5).run()
    recs05 = {j.id: j for j in sim05.jobs.values()}
    T05 = sim05.makespan
    busy05 = sum(j.gpu * ((j.finish or 0) - (j.start or 0))
                 for j in sim05.jobs.values())
    idle05 = 1.0 - busy05 / (4 * T05)
    _require((T05, busy05) == (25, 70), f"analytic budget .5 T/busy: {T05}, {busy05}")
    _require(abs(idle05 - 0.30) < EPS, f"analytic budget .5 idle: {idle05}")
    _require((recs05["A"].start, recs05["B"].start) == (5, 15),
             "analytic budget .5 did not retain FIFO")
    return {
        "fifo": {"T": fifo.T, "busy": fifo.busy, "idle": fifo.idle,
                 "starts": {"A": by_id["A"].start, "B": by_id["B"].start}},
        "budget_lambda_0.1": {"T": T01, "busy": busy01, "idle": idle01,
                              "starts": {"A": recs01["A"].start,
                                         "B": recs01["B"].start}},
        "budget_lambda_0.5": {"T": T05, "busy": busy05, "idle": idle05,
                              "starts": {"A": recs05["A"].start,
                                         "B": recs05["B"].start}},
    }


def verify_synthetic() -> dict[str, Any]:
    # Dynamic arrival + early initial completion.
    specs = (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 10, 10),
             Spec("C", 3, 2, 4, 4))
    running = (RunningSpec("R", 2, 5, 2),)
    fifo = fifo_schedule(4, specs, running)
    budget_sim = Sim(4, specs, initial_running=running, lam=0.5).run()
    budget = _realized(
        "budget", 4,
        [Rec(j.id, j.arrival, j.gpu, j.timeout, j.actual,
             j.start or 0, j.finish or 0) for j in budget_sim.jobs.values()],
        budget_sim.trace, [], len(budget_sim.plans))
    _require(fifo.T == 22 and budget.T == 22,
             f"synthetic dynamic T: FIFO={fifo.T}, budget={budget.T}")
    _require(fifo.busy == budget.busy == 72,
             f"synthetic dynamic busy: {fifo.busy}, {budget.busy}")

    # Timeout > actual duration: both stop exactly at the hard limit.
    xspecs = (Spec("X", 0, 2, 5, 30),)
    xfifo = fifo_schedule(2, xspecs, ())
    xsim = Sim(2, xspecs, lam=0.5).run()
    xbudget = _realized(
        "budget", 2,
        [Rec(j.id, j.arrival, j.gpu, j.timeout, j.actual,
             j.start or 0, j.finish or 0) for j in xsim.jobs.values()],
        xsim.trace, [], len(xsim.plans))
    _require(xfifo.T == xbudget.T == 5,
             f"synthetic timeout T: {xfifo.T}, {xbudget.T}")
    _require(xfifo.busy == xbudget.busy == 10,
             f"synthetic timeout busy: {xfifo.busy}, {xbudget.busy}")
    _require(xbudget.recs[0].finish == 5,
             "synthetic timeout did not stop at hard limit")
    return {
        "dynamic_early": {"fifo_T": fifo.T, "budget_T": budget.T,
                          "busy": fifo.busy},
        "timeout": {"fifo_T": xfifo.T, "budget_T": xbudget.T,
                    "busy": xfifo.busy, "finish": xbudget.recs[0].finish},
    }


def _print_T_table(title: str, groups: dict[str, Any]) -> None:
    print(f"\n{title}")
    print(f"{'group':<24}{'n':>5}{'FIFO sumT':>11}{'budget sumT':>13}"
          f"{'T red %':>9}{'win/tie/loss':>15}")
    for name, s in groups.items():
        if not s.get("n"):
            continue
        print(f"{name:<24}{s['n']:>5}{s['fifo_T_sum']:>11}{s['budget_T_sum']:>13}"
              f"{s['T_reduction_pct_of_fifo_sum']:>8.2f}%"
              f"{s['budget_shorter_win']:>8}/{s['tie']:<3}/{s['budget_longer_loss']:<3}")


def _print_idle_table(title: str, groups: dict[str, Any]) -> None:
    print(f"\n{title}")
    print(f"{'group':<24}{'n':>5}{'FIFO idle':>11}{'budget idle':>13}"
          f"{'pooled F':>10}{'pooled B':>10}{'pp(B-F)':>10}")
    for name, s in groups.items():
        if not s.get("n"):
            continue
        print(f"{name:<24}{s['n']:>5}"
              f"{s['fifo_idle_fraction_mean']*100:>10.2f}%"
              f"{s['budget_idle_fraction_mean']*100:>12.2f}%"
              f"{s['fifo_idle_fraction_pooled']*100:>9.2f}%"
              f"{s['budget_idle_fraction_pooled']*100:>9.2f}%"
              f"{s['idle_pp_diff_mean_budget_minus_fifo']:>+9.2f}")


def _flatten_groups(groups: dict[str, Any]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for k in ("all_1000", "cap4_nodes", "cases_with_4gpu_request"):
        out[k] = groups[k]
    for lam, s in groups["by_lambda"].items():
        out[f"lambda={lam}"] = s
    for mode, s in groups["by_arrival_mode"].items():
        out[f"arrival={mode}"] = s
    return out


def _write_csv(path: str, rows: list[dict[str, Any]]) -> None:
    fields = [
        "index", "seed", "status", "cap", "pending_n", "initial_running_n",
        "arrival_mode", "lambda", "has_4gpu_request", "fifo_T", "budget_T",
        "delta_T_budget_minus_fifo", "T_reduction_pct", "fifo_idle",
        "budget_idle", "idle_pp_diff_budget_minus_fifo", "busy",
        "fifo_timeout_jobs", "budget_timeout_jobs", "budget_plans",
    ]
    with open(path, "w", newline="", encoding="utf-8") as f:
        w = csv.DictWriter(f, fieldnames=fields)
        w.writeheader()
        for r in rows:
            w.writerow({k: r.get(k, "") for k in fields})


def _command() -> str:
    flags = ["-B"] if sys.flags.dont_write_bytecode else []
    return " ".join([sys.executable] + flags + sys.argv)


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--count", type=int, default=1000)
    ap.add_argument("--seed", type=int, default=MASTER_SEED)
    ap.add_argument("--output", default=os.path.join(
        RESULT_DIR, "scheduling_budget_vs_fifo_1000.json"))
    ap.add_argument("--csv", default=os.path.join(
        RESULT_DIR, "scheduling_budget_vs_fifo_1000.csv"))
    ap.add_argument("--progress", type=int, default=100)
    ap.add_argument("--case-index", type=int, default=None)
    args = ap.parse_args(argv[1:])

    analytic = verify_analytic()
    synthetic = verify_synthetic()

    if args.case_index is not None:
        case = make_case(args.case_index, args.seed)
        try:
            row = compare_case(case)
            print(json.dumps({"workload": case.workload(), "comparison": row},
                             ensure_ascii=False, indent=2, sort_keys=True))
            return 0
        except Exception as exc:  # noqa: BLE001 - replay must preserve diagnostics
            print(json.dumps({"workload": case.workload(),
                              "error": f"{type(exc).__name__}: {exc}",
                              "traceback": traceback.format_exc()},
                             ensure_ascii=False, indent=2, sort_keys=True))
            return 1

    if args.count <= 0:
        print("--count must be positive", file=sys.stderr)
        return 2

    print("ok - analytic FIFO/budget hand-check passed")
    print("ok - synthetic dynamic/early-completion and timeout cases passed")
    started = datetime.now(timezone.utc)
    t0 = time.perf_counter()
    rows: list[dict[str, Any]] = []
    valid = invalid = 0
    for i in range(args.count):
        case = make_case(i, args.seed)
        try:
            row = compare_case(case)
            valid += 1
        except Exception as exc:  # noqa: BLE001 - account for every case
            row = {
                "status": "invalid",
                "index": i,
                "seed": case.seed,
                "cap": case.cap,
                "arrival_mode": case.tags["arrival_mode"],
                "lambda": case.lam,
                "has_4gpu_request": any(sp.gpu == 4 for sp in case.specs),
                "workload": case.workload(),
                "error": f"{type(exc).__name__}: {exc}",
                "traceback": traceback.format_exc(),
            }
            invalid += 1
        rows.append(row)
        done = i + 1
        if args.progress and (done % args.progress == 0 or done == args.count):
            batch_start = done - (done % args.progress) + 1 if done % args.progress else done - args.progress + 1
            print(f"cases {batch_start}-{done}: valid={valid} invalid={invalid} "
                  f"elapsed={time.perf_counter() - t0:.1f}s", flush=True)
    elapsed = time.perf_counter() - t0

    valid_rows = [r for r in rows if r.get("status") == "pass"]
    groups = _groups(valid_rows)
    flat = _flatten_groups(groups)
    losses = sorted((r for r in valid_rows if r["budget_T"] > r["fifo_T"]),
                    key=lambda r: (r["budget_T"] - r["fifo_T"],
                                   r["T_reduction_pct"]), reverse=True)
    regressions = []
    for r in losses[:5]:
        regressions.append({
            "index": r["index"], "seed": r["seed"],
            "cap": r["cap"], "arrival_mode": r["arrival_mode"],
            "lambda": r["lambda"], "fifo_T": r["fifo_T"],
            "budget_T": r["budget_T"],
            "delta_T_budget_minus_fifo": r["delta_T_budget_minus_fifo"],
            "T_reduction_pct": r["T_reduction_pct"],
            "fifo_idle": r["fifo_idle"], "budget_idle": r["budget_idle"],
            "busy": r["busy"], "budget_plans": r["budget_plans"],
            "workload": r["workload"],
            "fifo_records": r["fifo_records"],
            "budget_records": r["budget_records"],
            "fifo_trace": r["fifo_trace"],
            "budget_trace": r["budget_trace"],
        })

    per_case = []
    heavy = {"workload", "fifo_records", "budget_records",
             "fifo_trace", "budget_trace"}
    for r in rows:
        out = {k: v for k, v in r.items() if k not in heavy}
        if r.get("status") != "pass":
            out["workload"] = r.get("workload")
        per_case.append(out)

    report = {
        "schema": "scheduling_budget_vs_fifo/v1",
        "generated_at": started.isoformat(),
        "command": _command(),
        "master_seed": args.seed,
        "count_requested": args.count,
        "attempted": len(rows),
        "valid_pairs": valid,
        "invalid_pairs": invalid,
        "excluded_cases": [],
        "script_elapsed_seconds": round(elapsed, 3),
        "metric_definitions": {
            "T": "max(realized finish) - 0; simulated wall time, not Python CPU time",
            "busy": "sum(gpu_i * (finish_i - start_i)) over realized intervals",
            "idle_fraction": "1 - busy / (G*T); unallocated GPU-card-time",
            "idle_pp_diff": "(budget_idle - fifo_idle) * 100; negative means budget less idle",
            "T_reduction_pct": "(fifo_T - budget_T) / fifo_T * 100; positive means budget faster",
            "paired_work": "both policies use identical specs, initial running state, timeouts and hidden actual durations",
        },
        "self_checks": {"analytic": analytic, "synthetic": synthetic},
        "overall": groups["all_1000"],
        "groups": groups,
        "regression_count": len(losses),
        "regressions": regressions,
        "per_case": per_case,
        "limitations": [
            "Simulated discrete time only; script CPU overhead is not included in T.",
            "GPU idle fraction is unallocated GPU-card-time, not NVIDIA kernel utilization.",
            "The budget policy uses hard timeout reservations while actual early completion is engine-visible only at completion; search is permutation+earliest-placement, not a global online optimizer.",
            "These 1000 workloads do not prove production robustness or global Pareto superiority.",
        ],
    }
    os.makedirs(os.path.dirname(args.output), exist_ok=True)
    with open(args.output, "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False, indent=2, sort_keys=True)
        f.write("\n")
    os.makedirs(os.path.dirname(args.csv), exist_ok=True)
    _write_csv(args.csv, per_case)

    print(f"\nwrote {args.output}")
    print(f"wrote {args.csv}")
    print(f"valid_pairs={valid} invalid_pairs={invalid} "
          f"script_elapsed={elapsed:.3f}s (NOT simulated T)")
    _print_T_table("Wall time / makespan (simulated)", flat)
    _print_idle_table("GPU idle fraction (unallocated card-time)", flat)
    print(f"\nregressions where budget T > FIFO T: {len(losses)}")
    for r in regressions:
        print(f"  index={r['index']} seed={r['seed']} cap={r['cap']} "
              f"mode={r['arrival_mode']} lambda={r['lambda']:g} "
              f"FIFO T={r['fifo_T']} budget T={r['budget_T']} "
              f"delta={r['delta_T_budget_minus_fifo']:+d}")
    return 0 if invalid == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
