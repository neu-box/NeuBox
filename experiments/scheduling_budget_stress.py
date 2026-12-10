#!/usr/bin/env python3
"""Stress runner for experiments/scheduling_budget.py (stdlib only).

Generates a fixed, seed-reproducible suite of 1000 valid workloads, runs every
case, audits it independently, and writes a JSON report.  No production code is
imported and no GPU/network/service is touched.

Example:
  python3 -B experiments/scheduling_budget_stress.py \
    --count 1000 --seed 20261207 \
    --output experiments/results/scheduling_budget_stress_1000.json

Replay one generated case without running the suite:
  python3 -B experiments/scheduling_budget_stress.py --case-index 137 --seed 20261207
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
import argparse
import json
import os
import random
import sys
import time
import traceback
from typing import Any, Optional

from scheduling_budget import (
    Job, Plan, RunningSpec, Sim, Spec, enumerate_plans, grid_oracle,
)

EPS = 1e-9
MASTER_SEED = 20261207
REPORT_DIR = os.path.join(os.path.dirname(__file__), "results")


def _require(ok: bool, msg: str) -> None:
    if not ok:
        raise AssertionError(msg)


def sweep_capacity(intervals: list[tuple[int, int, int, str]], cap: int) -> None:
    """Independent half-open event sweep; raises on over-capacity."""
    events: dict[int, list[tuple[int, str]]] = {}
    for start, finish, gpu, jid in intervals:
        _require(finish > start, f"nonpositive interval for {jid}: {start}..{finish}")
        _require(gpu > 0, f"nonpositive gpu for {jid}")
        events.setdefault(start, []).append((gpu, jid))
        events.setdefault(finish, []).append((-gpu, jid))
    used = 0
    for t in sorted(events):
        # Releases first, then starts.  Multiple starts at the same instant are
        # all applied, so two jobs starting together are counted twice, while a
        # job cannot be both running and planned at the same plan snapshot.
        for delta, jid in sorted(events[t], key=lambda x: (x[0] > 0, x[1])):
            used += delta
            _require(used >= 0, f"negative occupancy at t={t} by {jid}")
            _require(used <= cap, f"capacity {cap} exceeded at t={t} by {jid}: {used}")


@dataclass(frozen=True)
class Case:
    index: int
    seed: int
    cap: int
    specs: tuple[Spec, ...]
    initial_running: tuple[RunningSpec, ...]
    D1: float
    beta: float
    Dmax: float
    lam: float
    tags: dict[str, Any]

    def workload(self) -> dict[str, Any]:
        return {
            "index": self.index,
            "seed": self.seed,
            "cap": self.cap,
            "D1": self.D1,
            "beta": self.beta,
            "Dmax": self.Dmax,
            "lambda": self.lam,
            "tags": self.tags,
            "initial_running": [
                {"id": r.id, "gpu": r.gpu, "timeout": r.timeout,
                 "actual": r.actual, "start": r.start}
                for r in self.initial_running
            ],
            "specs": [
                {"id": s.id, "arrival": s.arrival, "gpu": s.gpu,
                 "timeout": s.timeout, "actual": s.actual}
                for s in self.specs
            ],
        }


def _pick_timeout(rng: random.Random, cls: str) -> int:
    if cls == "short":
        return rng.randint(1, 3)
    if cls == "medium":
        return rng.randint(4, 8)
    if cls == "long":
        return rng.randint(9, 18)
    return rng.randint(19, 30)


def _pick_actual(rng: random.Random, timeout: int, mode: str) -> int:
    if mode == "early":
        return rng.randint(1, timeout - 1) if timeout > 1 else 1
    if mode == "exact":
        return timeout
    if mode == "late":
        return timeout + rng.randint(1, 10)
    which = rng.choice(("early", "exact", "late"))
    return _pick_actual(rng, timeout, which)


def _parts_for_total(total: int, cap: int, rng: random.Random,
                     max_parts: int = 3) -> list[int]:
    parts: list[int] = []
    left = total
    while left > 0 and len(parts) < max_parts:
        if len(parts) == max_parts - 1:
            g = left
        else:
            g = rng.randint(1, left)
        g = min(g, left, cap)
        parts.append(g)
        left -= g
    if left:
        parts.append(left)
    return parts


def _initial_parts(kind: str, cap: int, rng: random.Random) -> list[int]:
    if kind == "none":
        return []
    if kind == "single":
        return [rng.randint(1, cap)]
    if kind == "fragmented":
        choices = [[1, 1], [1, 2], [2, 1], [1, 1, 1], [1, 1, 2], [2, 2]]
        choices = [c for c in choices if sum(c) <= cap and len(c) >= 2]
        return rng.choice(choices) if choices else [1, 1]
    if kind == "saturated":
        return _parts_for_total(cap, cap, rng, max_parts=rng.randint(1, 3))
    if kind == "near_full":
        total = max(1, cap - 1)
        return _parts_for_total(total, cap, rng, max_parts=rng.randint(1, 3))
    # random packing, often leaving a fragmented hole
    parts: list[int] = []
    left = cap
    while left > 0 and len(parts) < 3 and rng.random() < 0.65:
        g = rng.randint(1, left)
        parts.append(g)
        left -= g
    return parts


def make_case(index: int, master_seed: int = MASTER_SEED) -> Case:
    seed = master_seed + index
    rng = random.Random(seed)

    cap = rng.choices((4, 3, 5, 2, 6), weights=(78, 8, 6, 5, 3))[0]
    if index % 250 == 0:
        pending_n = 8
    elif index % 125 == 0:
        pending_n = 7
    else:
        pending_n = rng.choices((1, 2, 3, 4, 5, 6),
                                weights=(1, 2, 3, 3, 2, 1))[0]

    arrival_mode = ("batch", "dynamic", "mixed", "staggered")[index % 4]
    if arrival_mode == "batch":
        arrivals = [0] * pending_n
    elif arrival_mode == "dynamic":
        arrivals = sorted(rng.randint(0, 8) for _ in range(pending_n))
    elif arrival_mode == "mixed":
        k = rng.randint(1, max(1, pending_n - 1)) if pending_n > 1 else pending_n
        arrivals = [0] * k + sorted(rng.randint(1, 7)
                                    for _ in range(pending_n - k))
    else:
        t = 0
        arrivals = []
        for _ in range(pending_n):
            t += rng.randint(0, 2)
            arrivals.append(t)

    initial_kind = ("none", "single", "fragmented", "saturated",
                    "near_full", "random")[index % 6]
    initial_gpus = _initial_parts(initial_kind, cap, rng)
    actual_mode = rng.choices(("early", "exact", "late", "mixed"),
                              weights=(3, 3, 3, 2))[0]

    timeout_classes: list[str] = []
    actual_gt_timeout = 0
    specs: list[Spec] = []
    for j, arrival in enumerate(arrivals):
        max_g = min(4, cap)
        if index % 10 == 0 and cap >= 4:
            g = 4
        elif index % 10 == 1 and cap >= 3:
            g = 3
        elif index % 10 == 2 and cap >= 2:
            g = 2
        else:
            g = rng.choices(tuple(range(1, max_g + 1)),
                            weights=tuple(range(max_g, 0, -1)))[0]
        tcls = rng.choices(("short", "medium", "long", "very_long"),
                           weights=(3, 4, 2, 1))[0]
        timeout = _pick_timeout(rng, tcls)
        actual = _pick_actual(rng, timeout, actual_mode)
        actual_gt_timeout += int(actual > timeout)
        timeout_classes.append(tcls)
        specs.append(Spec(f"c{index:04d}_j{j}", arrival, g, timeout, actual))

    initial: list[RunningSpec] = []
    for j, g in enumerate(initial_gpus):
        tcls = rng.choices(("short", "medium", "long", "very_long"),
                           weights=(3, 4, 2, 1))[0]
        timeout = _pick_timeout(rng, tcls)
        actual = _pick_actual(rng, timeout, actual_mode)
        actual_gt_timeout += int(actual > timeout)
        timeout_classes.append("running_" + tcls)
        initial.append(RunningSpec(f"c{index:04d}_r{j}", g, timeout, actual, 0))

    budget_kind = ("zero", "tight", "medium", "loose")[(index // 4) % 4]
    beta = rng.choice((0.0, 0.25, 0.5, 1.0, 1.5))
    if budget_kind == "zero":
        D1, Dmax = 0.0, 0.0
    elif budget_kind == "tight":
        D1, Dmax = rng.uniform(1.0, 6.0), rng.choice((0.5, 1.0, 2.0, 3.0))
    elif budget_kind == "medium":
        D1, Dmax = rng.uniform(2.0, 10.0), rng.choice((4.0, 5.0, 8.0, 10.0))
    else:
        D1, Dmax = rng.uniform(5.0, 15.0), rng.choice((20.0, 30.0, 50.0))
    lam = rng.choice((0.01, 0.05, 0.1, 0.2, 0.5, 1.0, 2.0))

    used = sum(initial_gpus)
    tags = {
        "arrival_mode": arrival_mode,
        "initial_kind": initial_kind,
        "initial_used": used,
        "empty_initial": used == 0,
        "saturated_initial": used == cap,
        "fragmented_initial": len(initial_gpus) >= 2,
        "budget_kind": budget_kind,
        "actual_mode": actual_mode,
        "actual_gt_timeout_jobs": actual_gt_timeout,
        "pending_n": pending_n,
        "gpu_requests": [s.gpu for s in specs],
        "timeout_classes": timeout_classes,
        "max_timeout": max([s.timeout for s in specs] +
                           [r.timeout for r in initial] or [0]),
        "lambda": lam,
        "beta": beta,
        "D1": D1,
        "Dmax": Dmax,
    }
    return Case(index, seed, cap, tuple(specs), tuple(initial),
                D1, beta, Dmax, lam, tags)


class AuditedSim(Sim):
    """Sim subclass with independent audit hooks; policy code is untouched."""

    def __init__(self, *args: Any, **kwargs: Any):
        super().__init__(*args, **kwargs)
        self.anchor_ledger: dict[str, tuple[int, float]] = {}
        self.running_meta: dict[str, tuple[int, int]] = {}
        self.started_ids: set[str] = set()
        self.plan_audits = 0
        self.audit_errors: list[str] = []
        for j in self.running:
            _require(j.start is not None and j.hard_finish is not None,
                     f"bad initial running meta: {j.id}")
            self.running_meta[j.id] = (j.start, j.hard_finish)
            self.started_ids.add(j.id)

    def _check_anchors(self) -> None:
        for jid, (b, L) in self.anchor_ledger.items():
            j = self.job(jid)
            _require(j.b == b and j.L == L,
                     f"anchor changed for {jid}: {(b, L)} -> {(j.b, j.L)}")
            _require(abs(L - (b + self.budget_for(j.gpu))) < EPS,
                     f"anchor budget mismatch for {jid}")
        for j in self.jobs.values():
            if j.b is not None:
                _require(j.L is not None and abs(j.L - (j.b + self.budget_for(j.gpu))) < EPS,
                         f"bad anchor relation for {j.id}: b={j.b} L={j.L}")

    def _check_running_meta(self) -> None:
        for j in self.running:
            _require(j.id in self.running_meta,
                     f"running job {j.id} has no start/hard reservation record")
            _require((j.start, j.hard_finish) == self.running_meta[j.id],
                     f"running reservation changed for {j.id}: "
                     f"{self.running_meta[j.id]} -> {(j.start, j.hard_finish)}")

    def admit_due(self) -> None:
        before = dict(self.anchor_ledger)
        super().admit_due()
        self._check_anchors()
        for jid, (b, L) in before.items():
            _require(self.job(jid).b == b and self.job(jid).L == L,
                     f"arrival reset anchor for {jid}")
        for jid, (b, L) in list(self.anchor_ledger.items()):
            _require(self.job(jid).b == b and self.job(jid).L == L,
                     f"anchor ledger mismatch after arrival for {jid}")
        for j in self.jobs.values():
            if j.b is not None and j.id not in self.anchor_ledger:
                _require(j.admitted_at == self.now,
                         f"new anchor {j.id} has wrong admission time")
                self.anchor_ledger[j.id] = (j.b, j.L)
        self._check_running_meta()

    def replan(self) -> None:
        before_ledger = dict(self.anchor_ledger)
        before_n = len(self.plans)
        super().replan()
        self._check_anchors()
        for jid, (b, L) in before_ledger.items():
            _require(self.job(jid).b == b and self.job(jid).L == L,
                     f"replan reset anchor for {jid}")
        self._check_running_meta()
        if len(self.plans) > before_n:
            now, plan = self.plans[before_n]
            self._audit_plan(now, list(self.waiting), plan)

    def _audit_plan(self, now: int, waiting: list[Job], plan: Plan) -> None:
        ids = [j.id for j in waiting]
        _require(len(ids) == len(set(ids)), "duplicate waiting ids at plan")
        _require(set(plan.starts) == set(ids),
                 f"plan does not cover waiting jobs: {plan.starts} vs {ids}")
        _require(set(plan.order) == set(ids) and len(plan.order) == len(ids),
                 f"plan order is not a permutation: {plan.order}")
        for j in waiting:
            _require(j.start is None, f"planner received already-started {j.id}")
            _require(j.b is not None and j.L is not None, f"missing anchor {j.id}")
            s = plan.starts[j.id]
            _require(s >= now, f"planned start before now for {j.id}")
            _require(s >= j.arrival, f"planned start before arrival for {j.id}")
            _require(s <= j.L + EPS, f"planned start beyond L for {j.id}")
        starts_in_order = [plan.starts[jid] for jid in plan.order]
        _require(all(a <= b for a, b in zip(starts_in_order, starts_in_order[1:])),
                 f"plan order is not a start order: {plan.order} {plan.starts}")

        running = self.running_blocks()
        rids = [b.id for b in running]
        _require(not (set(rids) & set(ids)),
                 f"job both running and planned: {set(rids) & set(ids)}")
        intervals = [(b.start, b.finish, b.gpu, b.id) for b in running]
        intervals += [(plan.starts[j.id], plan.starts[j.id] + j.timeout, j.gpu, j.id)
                      for j in waiting]
        sweep_capacity(intervals, self.cap)

        cmax = max([now] + [b.finish for b in running] +
                   [plan.starts[j.id] + j.timeout for j in waiting])
        delay = sum(j.gpu * max(0, plan.starts[j.id] - j.b) for j in waiting)  # type: ignore[operator]
        objective = cmax + self.lam * float(delay)
        _require(plan.cmax == cmax, f"reported Cmax {plan.cmax} != {cmax}")
        _require(abs(plan.delay - delay) < EPS, f"reported delay {plan.delay} != {delay}")
        _require(abs(plan.objective - objective) < EPS,
                 f"reported J {plan.objective} != {objective}")
        self.plan_audits += 1

    def _start(self, j: Job) -> None:
        super()._start(j)
        _require(j.start == self.now, f"start time mismatch for {j.id}")
        _require(j.hard_finish == self.now + j.timeout,
                 f"hard reservation mismatch for {j.id}")
        _require(j.finish == self.now + min(j.actual, j.timeout),
                 f"finish mismatch for {j.id}")
        _require(j.id not in self.started_ids, f"duplicate start for {j.id}")
        self.started_ids.add(j.id)
        self.running_meta[j.id] = (j.start, j.hard_finish)
        self._check_anchors()
        self._check_running_meta()

    def _complete_due(self) -> None:
        before = {j.id: (j.start, j.hard_finish) for j in self.running}
        super()._complete_due()
        now_ids = {j.id for j in self.running}
        for jid, meta in before.items():
            if jid not in now_ids:
                j = self.job(jid)
                _require(meta == self.running_meta.get(jid),
                         f"completion changed reservation for {jid}")
                _require(j.finish == self.now,
                         f"job {jid} completed at {j.finish}, event at {self.now}")
                _require(j.finish == (j.start or 0) + min(j.actual, j.timeout),
                         f"early/late completion for {jid}")
        self._check_running_meta()
        self._check_anchors()

    def run(self) -> "AuditedSim":
        super().run()
        self._audit_final()
        return self

    def _audit_final(self) -> None:
        self._check_anchors()
        _require(len(self.started_ids) == len(self.jobs),
                 f"not every job started: {self.started_ids} vs {list(self.jobs)}")
        actual_intervals = []
        for j in self.jobs.values():
            _require(j.state == "done", f"job not done: {j.id}")
            _require(j.start is not None and j.finish is not None,
                     f"missing times: {j.id}")
            _require(j.finish == j.start + min(j.actual, j.timeout),
                     f"timeout/preemption mismatch: {j.id}")
            if j.b is not None:
                _require(j.start >= j.arrival, f"pre-arrival start: {j.id}")
                _require(j.start <= j.L + EPS, f"realized start beyond L: {j.id}")
            _require(self.running_meta.get(j.id) == (j.start, j.hard_finish),
                     f"start/hard reservation mutated for {j.id}")
            actual_intervals.append((j.start, j.finish, j.gpu, j.id))
        sweep_capacity(actual_intervals, self.cap)


def case_summary(case: Case, sim: Optional[Sim], status: str,
                 elapsed_ms: float) -> dict[str, Any]:
    out: dict[str, Any] = {
        "index": case.index,
        "seed": case.seed,
        "status": status,
        "elapsed_ms": round(elapsed_ms, 3),
        "cap": case.cap,
        "pending_n": len(case.specs),
        "initial_running_n": len(case.initial_running),
        "tags": case.tags,
    }
    if status != "pass":
        out["workload"] = case.workload()
    if sim is None:
        return out
    out.update({
        "events": len(sim.trace),
        "timeouts": sum(1 for _, kind, _ in sim.trace if kind == "timeout"),
        "plans": len(sim.plans),
        "plan_audits": getattr(sim, "plan_audits", None),
        "makespan": sim.makespan,
        "max_realized_delay": max((max(0, (j.start or 0) - j.b)
                                   for j in sim.jobs.values()
                                   if j.b is not None and j.start is not None),
                                  default=0),
        "weighted_realized_delay": sum(j.gpu * max(0, (j.start or 0) - j.b)
                                       for j in sim.jobs.values()
                                       if j.b is not None),
        "started": len(getattr(sim, "started_ids", ())),
    })
    return out


def run_case(case: Case, keep_failure_trace: bool = True) -> dict[str, Any]:
    t0 = time.perf_counter()
    sim: Optional[AuditedSim] = None
    status = "pass"
    error = None
    tb = None
    try:
        sim = AuditedSim(case.cap, case.specs,
                         initial_running=case.initial_running,
                         D1=case.D1, beta=case.beta, Dmax=case.Dmax,
                         lam=case.lam)
        sim.run()
    except Exception as exc:  # noqa: BLE001 - stress runner must record any failure
        status = "fail"
        error = f"{type(exc).__name__}: {exc}"
        tb = traceback.format_exc()
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    out = case_summary(case, sim, status, elapsed_ms)
    if status != "pass":
        out["error"] = error
        out["traceback"] = tb
        if keep_failure_trace and sim is not None:
            out["trace"] = sim.trace
            out["plans"] = [
                {"t": t, "order": p.order, "starts": p.starts,
                 "cmax": p.cmax, "delay": p.delay, "J": p.objective}
                for t, p in sim.plans
            ]
    return out


def _shape_key(case: Case) -> str:
    """Structural fingerprint excluding ids, so duplicate shapes are visible."""
    def spec_key(s: Spec) -> tuple[Any, ...]:
        return (s.arrival, s.gpu, s.timeout, s.actual)
    def run_key(r: RunningSpec) -> tuple[Any, ...]:
        return (r.gpu, r.timeout, r.actual, r.start)
    return json.dumps({
        "cap": case.cap, "D1": case.D1, "beta": case.beta,
        "Dmax": case.Dmax, "lambda": case.lam,
        "specs": [spec_key(s) for s in case.specs],
        "running": [run_key(r) for r in case.initial_running],
    }, sort_keys=True)


def _bump(d: dict[Any, int], key: Any) -> None:
    d[key] = d.get(key, 0) + 1


def run_suite(count: int, master_seed: int, output: str,
              progress: int = 100) -> dict[str, Any]:
    started = datetime.now(timezone.utc)
    t0 = time.perf_counter()
    per_case: list[dict[str, Any]] = []
    coverage: dict[str, dict[Any, int]] = {
        "cap": {}, "arrival_mode": {}, "pending_n": {}, "initial_kind": {},
        "budget_kind": {}, "actual_mode": {}, "timeout_class": {},
        "gpu_request": {}, "lambda": {}, "beta": {},
        "empty_initial": {}, "saturated_initial": {}, "fragmented_initial": {},
        "actual_gt_timeout_jobs": {},
    }
    shapes: set[str] = set()
    full_workloads: set[str] = set()
    passed = failed = 0
    total_ms = 0.0

    for i in range(count):
        case = make_case(i, master_seed)
        shapes.add(_shape_key(case))
        full_workloads.add(json.dumps(case.workload(), sort_keys=True))
        _bump(coverage["cap"], case.cap)
        _bump(coverage["arrival_mode"], case.tags["arrival_mode"])
        _bump(coverage["pending_n"], case.tags["pending_n"])
        _bump(coverage["initial_kind"], case.tags["initial_kind"])
        _bump(coverage["budget_kind"], case.tags["budget_kind"])
        _bump(coverage["actual_mode"], case.tags["actual_mode"])
        _bump(coverage["empty_initial"], case.tags["empty_initial"])
        _bump(coverage["saturated_initial"], case.tags["saturated_initial"])
        _bump(coverage["fragmented_initial"], case.tags["fragmented_initial"])
        _bump(coverage["actual_gt_timeout_jobs"],
              case.tags["actual_gt_timeout_jobs"] > 0)
        _bump(coverage["lambda"], case.tags["lambda"])
        _bump(coverage["beta"], case.tags["beta"])
        for g in case.tags["gpu_requests"]:
            _bump(coverage["gpu_request"], g)
        for tc in case.tags["timeout_classes"]:
            _bump(coverage["timeout_class"], tc)

        result = run_case(case)
        per_case.append(result)
        total_ms += result["elapsed_ms"]
        if result["status"] == "pass":
            passed += 1
        else:
            failed += 1
        done = i + 1
        if progress and (done % progress == 0 or done == count):
            batch_start = done - (done % progress) + 1 if done % progress else done - progress + 1
            print(f"cases {batch_start}-{done}: pass={passed} fail={failed} "
                  f"elapsed={time.perf_counter() - t0:.1f}s", flush=True)

    elapsed = time.perf_counter() - t0
    report = {
        "schema": "scheduling_budget_stress/v1",
        "generated_at": started.isoformat(),
        "command": " ".join([sys.executable] +
                            (["-B"] if sys.flags.dont_write_bytecode else []) +
                            sys.argv),
        "master_seed": master_seed,
        "count_requested": count,
        "attempted": len(per_case),
        "passed": passed,
        "failed": failed,
        "unique_case_seeds": len({c["seed"] for c in per_case}),
        "unique_workloads": len(full_workloads),
        "unique_shapes": len(shapes),
        "elapsed_seconds": round(elapsed, 3),
        "per_case_elapsed_ms_sum": round(total_ms, 3),
        "coverage": {k: dict(sorted(v.items(), key=lambda kv: str(kv[0])))
                     for k, v in coverage.items()},
        "coverage_bounds": {
            "caps": "2-6, primarily 4",
            "pending_jobs": "1-6 mostly; deterministic 7/8 cases near the toy limit",
            "gpu_requests": "1/2/3/4 where capacity permits",
            "arrivals": "batch, dynamic, mixed, staggered discrete integers",
            "initial_occupancy": "none/single/fragmented/saturated/near-full/random",
            "timeouts": "short 1-3, medium 4-8, long 9-18, very-long 19-30",
            "actuals": "early/exact/late/mixed relative to hard timeout",
            "budgets": "zero/tight/medium/loose D1/beta/Dmax strata",
            "planner": "permutation+earliest placement, supports <=8 waiting jobs",
        },
        "scope_notes": {
            "hard_timeouts": "All 1000 valid workloads use finite integer timeout>=1; the planner reserves exactly timeout. Unknown-limit running jobs are unsupported and rejected.",
            "hidden_actuals": "Actual durations are engine-only and never passed to the planner.",
            "search": "Permutation plus earliest feasible placement is a limited offline search; the integer-grid oracle is only a tiny-case check, not a global online Pareto proof.",
            "main_count": "The 1000-case total contains only valid finite-timeout workloads; negative/unknown-input rejection is reported separately.",
        },
        "per_case": per_case,
    }
    os.makedirs(os.path.dirname(output), exist_ok=True)
    with open(output, "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False, indent=2, sort_keys=True)
        f.write("\n")
    return report


def _pareto(plans: list[Plan]) -> set[tuple[int, float]]:
    out: set[tuple[int, float]] = set()
    for p in plans:
        dominated = any(q.cmax <= p.cmax and q.delay <= p.delay + EPS
                        and (q.cmax < p.cmax or q.delay < p.delay - EPS)
                        for q in plans)
        if not dominated:
            out.add((p.cmax, round(p.delay, 9)))
    return out


def supplemental_grid(seed: int, count: int = 30) -> dict[str, Any]:
    findings = []
    matched = 0
    for i in range(count):
        rng = random.Random(seed + 700000 + i)
        cap = rng.choice((3, 4))
        n = rng.choice((2, 2, 3))
        running = []
        if rng.random() < 0.35:
            g = rng.randint(1, cap - 1)
            running = [RunningSpec(f"g{i}_r", g, rng.randint(1, 3),
                                   rng.randint(1, 3), 0)]
        specs = tuple(
            Spec(f"g{i}_j{j}", 0, rng.randint(1, min(3, cap)),
                 rng.randint(1, 4), None) for j in range(n)
        )
        lam = rng.choice((0.1, 0.5, 1.0))
        base = {"case": i, "cap": cap, "lam": lam,
                "specs": [s.__dict__ for s in specs],
                "running": [r.__dict__ for r in running]}
        try:
            sim = Sim(cap, specs, initial_running=tuple(running),
                      D1=4.0, beta=0.5, Dmax=4.0, lam=lam)
            sim.admit_due()
            enum = enumerate_plans(0, cap, sim.running_blocks(), sim.waiting, lam)
            grid = grid_oracle(0, cap, sim.running_blocks(), sim.waiting, lam)
            if not enum or not grid:
                findings.append({**base, "reason": "empty plan set"})
                continue
            eb = min(p.objective for p in enum)
            gb = min(p.objective for p in grid)
            pe, pg = _pareto(enum), _pareto(grid)
            ok = abs(eb - gb) < EPS and pe == pg
            matched += int(ok)
            if not ok:
                findings.append({
                    **base, "enum_best": eb, "grid_best": gb,
                    "enum_pareto": sorted(pe), "grid_pareto": sorted(pg),
                })
        except Exception as exc:  # noqa: BLE001 - report search-quality findings
            findings.append({**base, "error": f"{type(exc).__name__}: {exc}",
                             "traceback": traceback.format_exc()})
    return {"attempted": count, "matched": matched,
            "discrepancies": len(findings), "findings": findings}


def _first_observable_difference(t1: list[tuple[int, str, str]],
                                 t2: list[tuple[int, str, str]]) -> Optional[int]:
    times = sorted({t for t, kind, _ in t1 + t2 if kind in ("finish", "timeout")})
    for t in times:
        a = sorted((kind, text) for tt, kind, text in t1 if tt == t and kind in ("finish", "timeout"))
        b = sorted((kind, text) for tt, kind, text in t2 if tt == t and kind in ("finish", "timeout"))
        if a != b:
            return t
    return None


def supplemental_input_rejection() -> dict[str, Any]:
    """Negative/unknown-input checks; supplementary, never counted in the 1000."""
    attempts = [
        ("capacity_zero", lambda: Sim(0, ())),
        ("gpu_zero", lambda: Sim(2, (Spec("a", 0, 0, 1),))),
        ("gpu_over_capacity", lambda: Sim(2, (Spec("a", 0, 3, 1),))),
        ("negative_arrival", lambda: Sim(2, (Spec("a", -1, 1, 1),))),
        ("zero_timeout", lambda: Sim(2, (Spec("a", 0, 1, 0),))),
        ("unknown_timeout", lambda: Sim(2, (Spec("a", 0, 1, None),))),
        ("zero_actual", lambda: Sim(2, (Spec("a", 0, 1, 1, 0),))),
        ("duplicate_id", lambda: Sim(2, (Spec("a", 0, 1, 1), Spec("a", 1, 1, 1)))),
        ("bad_D1", lambda: Sim(2, (Spec("a", 0, 1, 1),), D1=-1)),
        ("bad_beta", lambda: Sim(2, (Spec("a", 0, 1, 1),), beta=float("nan"))),
        ("bad_Dmax", lambda: Sim(2, (Spec("a", 0, 1, 1),), Dmax=-1)),
        ("bad_lambda", lambda: Sim(2, (Spec("a", 0, 1, 1),), lam=-1)),
        ("unknown_running_timeout",
         lambda: Sim(2, (), initial_running=(RunningSpec("r", 1, None),))),
    ]
    rejected = 0
    accepted = []
    for name, make in attempts:
        try:
            make()
        except (ValueError, TypeError):
            rejected += 1
        else:
            accepted.append(name)
    return {"attempted": len(attempts), "rejected": rejected,
            "unexpected_accepts": accepted,
            "counted_in_1000": False}

def supplemental_differential(seed: int, count: int = 30) -> dict[str, Any]:
    failures = []
    passed = 0
    for i in range(count):
        rng = random.Random(seed + 800000 + i)
        cap = 4
        n = rng.randint(2, 4)
        specs = []
        for j in range(n):
            timeout = rng.randint(1, 8)
            actual = rng.randint(1, timeout + 8)
            specs.append(Spec(f"d{i}_j{j}", 0, rng.randint(1, 4),
                              timeout, actual))
        # Same timeouts/inputs, different hidden actual durations.
        specs2 = [Spec(s.id, s.arrival, s.gpu, s.timeout,
                       s.timeout + rng.randint(1, 8)) for s in specs]
        lam = rng.choice((0.1, 0.5, 1.0))
        base = {"case": i, "cap": cap, "lam": lam,
                "specs": [s.__dict__ for s in specs],
                "specs2": [s.__dict__ for s in specs2]}
        try:
            a = Sim(cap, tuple(specs), D1=6.0, beta=0.5, Dmax=8.0, lam=lam).run()
            b = Sim(cap, tuple(specs2), D1=6.0, beta=0.5, Dmax=8.0, lam=lam).run()
            tdiff = _first_observable_difference(a.trace, b.trace)
            if tdiff is None:
                ok = a.trace == b.trace
            else:
                da = [x for x in a.trace if x[0] < tdiff]
                db = [x for x in b.trace if x[0] < tdiff]
                ok = da == db
            passed += int(ok)
            if not ok:
                failures.append({
                    **base, "first_observable_diff": tdiff,
                    "trace_a": a.trace, "trace_b": b.trace,
                })
        except Exception as exc:  # noqa: BLE001
            failures.append({**base, "error": f"{type(exc).__name__}: {exc}",
                             "traceback": traceback.format_exc()})
    return {"attempted": count, "passed": passed,
            "failed": len(failures), "failures": failures}


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--count", type=int, default=1000)
    ap.add_argument("--seed", type=int, default=MASTER_SEED)
    ap.add_argument("--output", default=os.path.join(
        REPORT_DIR, "scheduling_budget_stress_1000.json"))
    ap.add_argument("--progress", type=int, default=100)
    ap.add_argument("--case-index", type=int, default=None,
                    help="replay exactly one generated case and print its JSON")
    ap.add_argument("--no-supplemental", action="store_true")
    args = ap.parse_args(argv[1:])

    if args.case_index is not None:
        case = make_case(args.case_index, args.seed)
        result = run_case(case, keep_failure_trace=True)
        print(json.dumps({"workload": case.workload(), "result": result},
                         ensure_ascii=False, indent=2, sort_keys=True))
        return 0 if result["status"] == "pass" else 1

    if args.count <= 0:
        print("--count must be positive", file=sys.stderr)
        return 2
    report = run_suite(args.count, args.seed, args.output, args.progress)
    if not args.no_supplemental:
        grid = supplemental_grid(args.seed)
        diff = supplemental_differential(args.seed)
        reject = supplemental_input_rejection()
        report["supplemental"] = {"grid_oracle": grid,
                                  "hidden_actual_differential": diff,
                                  "input_rejection": reject}
        with open(args.output, "w", encoding="utf-8") as f:
            json.dump(report, f, ensure_ascii=False, indent=2, sort_keys=True)
            f.write("\n")
    print(f"wrote {args.output}")
    print(json.dumps({k: report[k] for k in
                      ("count_requested", "attempted", "passed", "failed",
                       "unique_shapes", "elapsed_seconds")},
                     ensure_ascii=False, sort_keys=True))
    if "supplemental" in report:
        s = report["supplemental"]
        print("supplemental grid:", {k: s["grid_oracle"][k]
                                     for k in ("attempted", "matched", "discrepancies")})
        print("supplemental differential:", {k: s["hidden_actual_differential"][k]
                                             for k in ("attempted", "passed", "failed")})
        print("supplemental input rejection:", {k: s["input_rejection"][k]
                                                for k in ("attempted", "rejected",
                                                          "unexpected_accepts")})
    return 0 if report["failed"] == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
