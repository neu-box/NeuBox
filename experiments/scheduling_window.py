#!/usr/bin/env python3
"""Strict-window backfill vs strict FIFO, with optional hard timeouts.

New isolated experiment.  It does not modify the old budget policy, comparator,
generator, or results.

Policy "window":
  * start fitting FIFO heads immediately, even if timeout is None;
  * if the head cannot fit, derive the earliest provable finite head reservation
    T from running finite-timeout HARD release bounds (start+timeout).  Running
    timeout=None jobs are occupied forever for prediction;
  * no finite T => no conflicting backfill;
  * with finite T, scan later waiting jobs in FIFO order and start only finite-
    timeout candidates with now+timeout <= T and gpu <= actual free cards;
  * recompute T after every admission and reject anything that would push it;
  * no bypass counters, no cross-window delay budget, no lambda exception.

Engine: finite-timeout jobs execute min(hidden actual,timeout); missing-timeout
jobs execute natural hidden actual; actual=None means persistent.  Planning
never reads actual.  EOF actual completion releases cards and triggers a fresh
event.  Horizon runs stop observation without claiming completion.

Usage:
  python3 -B experiments/scheduling_window.py [all|demo|checks|run]
  python3 -B experiments/scheduling_window.py run --count 1000 --seed 20261207
  python3 -B experiments/scheduling_window.py run --case-index 137 --rate 0.5
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
import argparse
import csv
import json
import math
import os
import random
import statistics
import sys
import time
import traceback
from typing import Any, Optional

from scheduling_budget_stress import MASTER_SEED, make_case

EPS = 1e-9
RESULT_DIR = os.path.join(os.path.dirname(__file__), "results")
DEFAULT_RATES = (0.0, 0.25, 0.5, 0.75, 1.0)
COMPARE_REPORT = os.path.join(RESULT_DIR, "scheduling_budget_vs_fifo_1000.json")
MASK64 = (1 << 64) - 1


class WindowError(RuntimeError):
    pass


def _require(ok: bool, msg: str) -> None:
    if not ok:
        raise WindowError(msg)


def _p95(values: list[float]) -> Optional[float]:
    if not values:
        return None
    s = sorted(values)
    return s[max(0, math.ceil(0.95 * len(s)) - 1)]


def _mix64(x: int) -> int:
    x = (x + 0x9E3779B97F4A7C15) & MASK64
    x = ((x ^ (x >> 30)) * 0xBF58476D1CE4E5B9) & MASK64
    x = ((x ^ (x >> 27)) * 0x94D049BB133111EB) & MASK64
    return (x ^ (x >> 31)) & MASK64


@dataclass(frozen=True)
class WSpec:
    id: str
    arrival: int
    gpu: int
    timeout: Optional[int]
    actual: Optional[int]
    seq: int


@dataclass(frozen=True)
class WRun:
    id: str
    gpu: int
    timeout: Optional[int]
    actual: Optional[int]
    start: int = 0


@dataclass(frozen=True)
class WCase:
    cap: int
    specs: tuple[WSpec, ...]
    initial_running: tuple[WRun, ...]
    meta: dict[str, Any]


@dataclass
class WJob:
    id: str
    arrival: int
    gpu: int
    timeout: Optional[int]
    actual: Optional[int]
    seq: int
    initial: bool = False
    state: str = "pending"
    start: Optional[int] = None
    finish: Optional[int] = None
    hard_finish: Optional[int] = None

    @property
    def key(self) -> tuple[int, int]:
        return (self.arrival, self.seq)


def _check_optional_int(name: str, v: Any, minimum: int) -> None:
    if v is None:
        return
    if isinstance(v, bool) or not isinstance(v, int) or v < minimum:
        raise WindowError(f"{name} must be None or int >= {minimum}: {v!r}")


def _finish_time(start: int, timeout: Optional[int],
                 actual: Optional[int]) -> Optional[int]:
    if timeout is not None:
        return start + (timeout if actual is None else min(actual, timeout))
    return start + actual if actual is not None else None


def mask_case(base: Any, rate: float, seed: int, panel_index: int) -> WCase:
    """Apply deterministic independent timeout masks to a base generator case."""
    _require(0.0 <= rate <= 1.0, f"bad missing rate {rate}")
    rng = random.Random(_mix64(seed ^ ((panel_index + 1) * 0xD1B54A32D192ED03)
                              ^ ((base.index + 1) * 0x94D049BB133111EB)))
    specs: list[WSpec] = []
    missing_submitted: list[str] = []
    for i, sp in enumerate(base.specs):
        actual = sp.actual if sp.actual is not None else sp.timeout
        miss = rng.random() < rate
        timeout = None if miss else sp.timeout
        if miss:
            missing_submitted.append(sp.id)
        specs.append(WSpec(sp.id, sp.arrival, sp.gpu, timeout, actual, i))
    initial: list[WRun] = []
    missing_initial: list[str] = []
    for i, rs in enumerate(base.initial_running):
        actual = rs.actual if rs.actual is not None else rs.timeout
        miss = rng.random() < rate
        timeout = None if miss else rs.timeout
        if miss:
            missing_initial.append(rs.id)
        initial.append(WRun(rs.id, rs.gpu, timeout, actual, rs.start))
    return WCase(base.cap, tuple(specs), tuple(initial), {
        "base_index": base.index,
        "base_seed": base.seed,
        "panel_index": panel_index,
        "missing_rate": rate,
        "missing_initial": missing_initial,
        "missing_submitted": missing_submitted,
    })


def manual_case(name: str, cap: int, running: list[WRun],
                specs: list[WSpec]) -> WCase:
    return WCase(cap, tuple(specs), tuple(running), {"name": name})


class Sim:
    def __init__(self, case: WCase, policy: str):
        _require(cap_ok := case.cap > 0, "capacity must be positive")
        _require(policy in ("fifo", "window"), f"bad policy {policy}")
        self.case = case
        self.cap = case.cap
        self.policy = policy
        self.jobs: dict[str, WJob] = {}
        self.pending: list[WJob] = []
        self.waiting: list[WJob] = []
        self.running: list[WJob] = []
        self.trace: list[tuple[int, str, str]] = []
        self.admissions: list[dict[str, Any]] = []
        self.started_ids: list[str] = []
        self.now = 0

        for i, rs in enumerate(case.initial_running):
            _check_optional_int("running timeout", rs.timeout, 1)
            _check_optional_int("running actual", rs.actual, 1)
            _require(1 <= rs.gpu <= self.cap, f"bad running gpu {rs.gpu}")
            _require(rs.start >= 0, "bad running start")
            _require(rs.id not in self.jobs, f"duplicate id {rs.id}")
            j = WJob(rs.id, 0, rs.gpu, rs.timeout, rs.actual, -1 - i,
                     initial=True, state="running", start=rs.start,
                     hard_finish=(rs.start + rs.timeout
                                  if rs.timeout is not None else None),
                     finish=_finish_time(rs.start, rs.timeout, rs.actual))
            self.jobs[j.id] = j
            self.running.append(j)
            self.started_ids.append(j.id)
            self.trace.append((0, "running",
                               f"{j.id} g={j.gpu} timeout={j.timeout}"))
        for i, sp in enumerate(case.specs):
            _check_optional_int("timeout", sp.timeout, 1)
            _check_optional_int("actual", sp.actual, 1)
            _require(sp.arrival >= 0, f"bad arrival {sp.arrival}")
            _require(1 <= sp.gpu <= self.cap, f"bad gpu {sp.gpu}")
            _require(sp.id not in self.jobs, f"duplicate id {sp.id}")
            j = WJob(sp.id, sp.arrival, sp.gpu, sp.timeout, sp.actual, i)
            self.jobs[j.id] = j
            self.pending.append(j)
        self.pending.sort(key=lambda j: j.key)
        self._pi = 0
        self.free = self.cap - sum(j.gpu for j in self.running)

    def _start(self, j: WJob, now: int, kind: str = "start") -> None:
        _require(j.state == "waiting", f"starting non-waiting {j.id}")
        _require(j.gpu <= self.free, f"insufficient free for {j.id}")
        j.state = "running"
        j.start = now
        j.hard_finish = now + j.timeout if j.timeout is not None else None
        j.finish = _finish_time(now, j.timeout, j.actual)
        self.free -= j.gpu
        self.running.append(j)
        self.started_ids.append(j.id)
        self.trace.append((now, kind, f"{j.id} g={j.gpu}"))

    def _complete_due(self, now: int) -> None:
        for j in list(self.running):
            if j.finish == now:
                self.running.remove(j)
                self.free += j.gpu
                j.state = "done"
                kind = "timeout" if (j.timeout is not None and
                                     (j.actual is None or j.actual > j.timeout)) else "finish"
                self.trace.append((now, kind, f"{j.id}"))

    def _admit_due(self, now: int) -> None:
        while self._pi < len(self.pending) and self.pending[self._pi].arrival == now:
            j = self.pending[self._pi]
            self._pi += 1
            j.state = "waiting"
            self.waiting.append(j)
            self.trace.append((now, "admit", f"{j.id} g={j.gpu} p={j.timeout}"))

    def _head_reservation(self, now: int, head: WJob) -> Optional[int]:
        unknown = sum(r.gpu for r in self.running if r.timeout is None)
        if unknown + head.gpu > self.cap:
            return None
        times = [now] + sorted({r.hard_finish for r in self.running
                                if r.timeout is not None
                                and r.hard_finish is not None
                                and r.hard_finish > now})
        for t in times:
            occupied = unknown + sum(
                r.gpu for r in self.running
                if r.timeout is not None and r.hard_finish is not None
                and r.hard_finish > t)
            if self.cap - occupied >= head.gpu:
                return t
        return None

    def _dispatch_fifo(self, now: int) -> None:
        while self.waiting and self.waiting[0].gpu <= self.free:
            j = self.waiting.pop(0)
            self._start(j, now)

    def _dispatch_window(self, now: int) -> None:
        while self.waiting and self.waiting[0].gpu <= self.free:
            j = self.waiting.pop(0)
            self._start(j, now)
        if not self.waiting:
            return
        head = self.waiting[0]
        T = self._head_reservation(now, head)
        self.trace.append((now, "head_reserve",
                           f"{head.id} T={T} free={self.free}"))
        if T is None:
            return
        for cand in list(self.waiting[1:]):
            if cand.state != "waiting" or cand.timeout is None:
                continue
            if now + cand.timeout > T:
                continue
            if cand.gpu > self.free:
                continue
            queue_ids = [j.id for j in self.waiting]
            free_before = self.free
            idx = queue_ids.index(cand.id)
            self.waiting.remove(cand)
            self._start(cand, now, kind="backfill")
            T_after = self._head_reservation(now, head)
            if T_after is None or T_after > T:
                raise WindowError(
                    f"backfill {cand.id} pushed {head.id}: {T} -> {T_after}")
            self.admissions.append({
                "now": now, "head": head.id, "protected_T": T,
                "recomputed_T": T_after, "candidate": cand.id,
                "candidate_gpu": cand.gpu,
                "candidate_timeout": cand.timeout,
                "candidate_bound_finish": now + cand.timeout,
                "free_before": free_before, "free_after": self.free,
                "head_index": 0, "candidate_index": idx,
                "queue_ids": queue_ids,
            })

    def _next_event(self) -> Optional[int]:
        times = [j.finish for j in self.running if j.finish is not None]
        if self._pi < len(self.pending):
            times.append(self.pending[self._pi].arrival)
        times = [t for t in times if t > self.now]
        return min(times) if times else None

    def run(self, horizon: Optional[int] = None) -> "Sim":
        _require(horizon is None or horizon > 0, "horizon must be positive")
        self.now = 0
        while True:
            self._complete_due(self.now)
            self._admit_due(self.now)
            if self.policy == "fifo":
                self._dispatch_fifo(self.now)
            else:
                self._dispatch_window(self.now)
            if all(j.state == "done" for j in self.jobs.values()):
                break
            nxt = self._next_event()
            if horizon is not None:
                if nxt is None or nxt >= horizon:
                    break
            elif nxt is None:
                raise WindowError(
                    f"incomplete without horizon at t={self.now}: "
                    f"waiting={[j.id for j in self.waiting]}")
            _require(nxt > self.now, f"non-advancing event {nxt}")
            self.now = nxt
        audit_sim(self, horizon)
        return self

    def result(self, horizon: Optional[int] = None) -> dict[str, Any]:
        complete = all(j.finish is not None for j in self.jobs.values())
        T = max((j.finish for j in self.jobs.values()
                 if j.finish is not None), default=None) if complete else None
        busy_complete = sum(j.gpu * ((j.finish or 0) - (j.start or 0))
                            for j in self.jobs.values()
                            if j.start is not None and j.finish is not None)
        idle_complete = (1.0 - busy_complete / (self.cap * T)
                         if complete and T else None)
        busy_horizon = 0
        if horizon is not None:
            for j in self.jobs.values():
                if j.start is None:
                    continue
                end = horizon if j.finish is None else min(j.finish, horizon)
                busy_horizon += j.gpu * max(0, end - j.start)
            observed_idle = 1.0 - busy_horizon / (self.cap * horizon)
        else:
            busy_horizon = busy_complete
            observed_idle = None
        waits = [j.start - j.arrival for j in self.jobs.values()
                 if not j.initial and j.start is not None]
        records = [{
            "id": j.id, "arrival": j.arrival, "gpu": j.gpu,
            "timeout": j.timeout, "actual": j.actual,
            "initial": j.initial, "start": j.start, "finish": j.finish,
            "hard_finish": j.hard_finish,
            "timed_out": bool(j.timeout is not None and j.finish is not None
                              and (j.actual is None or j.actual > j.timeout)),
        } for j in self.jobs.values()]
        return {
            "policy": self.policy, "cap": self.cap, "complete": complete,
            "T": T, "busy": busy_complete, "idle": idle_complete,
            "observed_idle_horizon": observed_idle,
            "horizon_busy": busy_horizon if horizon is not None else None,
            "records": records,
            "starts": {j.id: j.start for j in self.jobs.values()},
            "finishes": {j.id: j.finish for j in self.jobs.values()},
            "waits": waits,
            "wait_mean": statistics.fmean(waits) if waits else None,
            "wait_p95": _p95(waits),
            "completed": [j.id for j in self.jobs.values() if j.finish is not None],
            "unfinished": [j.id for j in self.jobs.values() if j.finish is None],
            "waiting": [j.id for j in self.waiting],
            "running": [j.id for j in self.running],
            "admissions": list(self.admissions),
            "trace": list(self.trace),
            "started_ids": list(self.started_ids),
        }


def _duration_map_from_records(records: list[dict[str, Any]]) -> dict[str, Optional[int]]:
    return {r["id"]: (None if r["start"] is None or r["finish"] is None
                      else r["finish"] - r["start"])
            for r in records}


def _timeout_flags(records: list[dict[str, Any]]) -> dict[str, bool]:
    return {r["id"]: r["timed_out"] for r in records}


def sweep_capacity(intervals: list[tuple[int, int, int, str]], cap: int) -> None:
    events: dict[int, list[tuple[int, str]]] = {}
    for start, finish, gpu, jid in intervals:
        _require(finish > start, f"nonpositive interval {jid}")
        events.setdefault(start, []).append((gpu, jid))
        events.setdefault(finish, []).append((-gpu, jid))
    used = 0
    for t in sorted(events):
        for delta, jid in sorted(events[t], key=lambda x: (x[0] > 0, x[1])):
            used += delta
            _require(used >= 0, f"negative occupancy at {t}")
            _require(used <= cap, f"capacity exceeded at {t} by {jid}: {used}")


def audit_sim(sim: Sim, horizon: Optional[int] = None) -> None:
    complete = all(j.finish is not None for j in sim.jobs.values())
    _require(len(sim.started_ids) == len(set(sim.started_ids)),
             "duplicate start id")
    intervals = []
    for j in sim.jobs.values():
        if j.start is None:
            continue
        _require(j.start >= j.arrival, f"pre-arrival start {j.id}")
        if j.finish is not None:
            expected = _finish_time(j.start, j.timeout, j.actual)
            _require(j.finish == expected, f"bad finish for {j.id}")
            end = j.finish
        else:
            _require(horizon is not None, f"unfinished job without horizon {j.id}")
            end = horizon
        intervals.append((j.start, end, j.gpu, j.id))
    sweep_capacity(intervals, sim.cap)
    if horizon is None:
        _require(complete, "non-horizon run did not complete")
    _require(all(sim.trace[i][0] <= sim.trace[i + 1][0]
                 for i in range(len(sim.trace) - 1)),
             "trace time went backwards")
    groups: dict[tuple[int, str], list[dict[str, Any]]] = {}
    for a in sim.admissions:
        head = sim.jobs[a["head"]]
        cand = sim.jobs[a["candidate"]]
        _require(a["candidate_index"] > a["head_index"],
                 f"backfill candidate before head: {a}")
        _require(a["candidate_timeout"] is not None,
                 f"unknown-timeout backfill: {a}")
        _require(a["now"] + a["candidate_timeout"] <= a["protected_T"],
                 f"backfill exceeds window: {a}")
        _require(a["candidate_gpu"] <= a["free_before"],
                 f"backfill exceeds free cards: {a}")
        _require(a["candidate_gpu"] == a["free_before"] - a["free_after"],
                 f"backfill free accounting: {a}")
        _require(a["candidate_bound_finish"] <= a["protected_T"],
                 f"candidate bound beyond T: {a}")
        _require(a["recomputed_T"] is not None
                 and a["recomputed_T"] <= a["protected_T"],
                 f"T was pushed later: {a}")
        _require(cand.start == a["now"], f"candidate did not start now: {a}")
        _require(cand.finish is None or cand.finish <= a["protected_T"],
                 f"candidate finished after T: {a}")
        if horizon is None:
            _require(head.start is not None and head.start <= a["protected_T"],
                     f"head started after protected T: {head.id} {head.start} > "
                     f"{a['protected_T']}")
        groups.setdefault((a["now"], a["head"]), []).append(a)
    for key, group in groups.items():
        _require(len({a["protected_T"] for a in group}) == 1,
                 f"protected T changed within one dispatch: {key}")


def run_pair(case: WCase, horizon: Optional[int] = None) -> dict[str, Any]:
    fifo = Sim(case, "fifo").run(horizon).result(horizon)
    window = Sim(case, "window").run(horizon).result(horizon)
    if horizon is None:
        _require(fifo["complete"] and window["complete"],
                 "main pair did not complete")
        _require(fifo["busy"] == window["busy"],
                 f"paired busy mismatch: {fifo['busy']} vs {window['busy']}")
        _require(_duration_map_from_records(fifo["records"]) ==
                 _duration_map_from_records(window["records"]),
                 "paired per-job duration mismatch")
        _require(_timeout_flags(fifo["records"]) ==
                 _timeout_flags(window["records"]),
                 "paired timeout outcome mismatch")
    delta = (None if fifo["T"] is None or window["T"] is None
             else window["T"] - fifo["T"])
    return {
        "cap": case.cap,
        "meta": case.meta,
        "fifo": fifo,
        "window": window,
        "delta_T_window_minus_fifo": delta,
        "idle_pp_window_minus_fifo":
            (None if fifo["idle"] is None or window["idle"] is None
             else (window["idle"] - fifo["idle"]) * 100.0),
        "wait_mean_diff_window_minus_fifo":
            (None if fifo["wait_mean"] is None or window["wait_mean"] is None
             else window["wait_mean"] - fifo["wait_mean"]),
        "wait_p95_diff_window_minus_fifo":
            (None if fifo["wait_p95"] is None or window["wait_p95"] is None
             else window["wait_p95"] - fifo["wait_p95"]),
        "backfills": len(window["admissions"]),
    }


def summarize(rows: list[dict[str, Any]]) -> dict[str, Any]:
    if not rows:
        return {"n": 0}
    fifo_T = [r["fifo"]["T"] for r in rows]
    win_T = [r["window"]["T"] for r in rows]
    fifo_busy = [r["fifo"]["busy"] for r in rows]
    win_busy = [r["window"]["busy"] for r in rows]
    fifo_capT = sum(r["cap"] * r["fifo"]["T"] for r in rows)
    win_capT = sum(r["cap"] * r["window"]["T"] for r in rows)
    fifo_idle_time = sum(r["cap"] * r["fifo"]["T"] - r["fifo"]["busy"] for r in rows)
    win_idle_time = sum(r["cap"] * r["window"]["T"] - r["window"]["busy"] for r in rows)
    fifo_idle = [r["fifo"]["idle"] for r in rows]
    win_idle = [r["window"]["idle"] for r in rows]
    fifo_waits = [w for r in rows for w in r["fifo"]["waits"]]
    win_waits = [w for r in rows for w in r["window"]["waits"]]
    fifo_sum = sum(fifo_T)
    win_sum = sum(win_T)
    return {
        "n": len(rows),
        "fifo_T_sum": fifo_sum, "window_T_sum": win_sum,
        "fifo_T_mean": statistics.fmean(fifo_T),
        "window_T_mean": statistics.fmean(win_T),
        "T_reduction_pct_of_fifo_sum": (fifo_sum - win_sum) / fifo_sum * 100.0,
        "window_shorter_win": sum(w < f for w, f in zip(win_T, fifo_T)),
        "tie": sum(w == f for w, f in zip(win_T, fifo_T)),
        "window_longer_loss": sum(w > f for w, f in zip(win_T, fifo_T)),
        "fifo_idle_mean": statistics.fmean(fifo_idle),
        "window_idle_mean": statistics.fmean(win_idle),
        "fifo_idle_pooled": fifo_idle_time / fifo_capT,
        "window_idle_pooled": win_idle_time / win_capT,
        "idle_pp_diff_mean_window_minus_fifo":
            (statistics.fmean(win_idle) - statistics.fmean(fifo_idle)) * 100.0,
        "idle_pp_diff_pooled_window_minus_fifo":
            (win_idle_time / win_capT - fifo_idle_time / fifo_capT) * 100.0,
        "fifo_wait_mean": statistics.fmean(fifo_waits) if fifo_waits else None,
        "window_wait_mean": statistics.fmean(win_waits) if win_waits else None,
        "fifo_wait_p95": _p95(fifo_waits),
        "window_wait_p95": _p95(win_waits),
        "wait_mean_diff_window_minus_fifo":
            (statistics.fmean(win_waits) - statistics.fmean(fifo_waits))
            if fifo_waits and win_waits else None,
        "wait_p95_diff_window_minus_fifo":
            (_p95(win_waits) - _p95(fifo_waits))
            if fifo_waits and win_waits else None,
        "backfill_admissions": sum(r["backfills"] for r in rows),
        "fifo_busy_sum": sum(fifo_busy),
        "window_busy_sum": sum(win_busy),
        "regression_indices": [r["base_index"] for r in rows
                               if r["window"]["T"] > r["fifo"]["T"]],
    }


def panel_summary(rows: list[dict[str, Any]]) -> dict[str, Any]:
    valid = [r for r in rows if r.get("status") == "pass"]
    out = {
        "all_cases": summarize(valid),
        "cap4": summarize([r for r in valid if r["cap"] == 4]),
        "has_4gpu_request": summarize([r for r in valid if r["has_4gpu_request"]]),
        "unknown_initial": summarize([r for r in valid if r["missing_initial"] > 0]),
        "observed_missing": {
            "initial": sum(r["missing_initial"] for r in valid),
            "submitted": sum(r["missing_submitted"] for r in valid),
            "jobs": sum(r["jobs"] for r in valid),
        },
    }
    out["observed_missing"]["rate"] = (
        (out["observed_missing"]["initial"] + out["observed_missing"]["submitted"]) /
        out["observed_missing"]["jobs"]
        if out["observed_missing"]["jobs"] else 0.0)
    return out


def _row_for_case(case: WCase, pair: dict[str, Any]) -> dict[str, Any]:
    fifo, window = pair["fifo"], pair["window"]
    missing = case.meta
    return {
        "status": "pass",
        "base_index": missing["base_index"],
        "base_seed": missing["base_seed"],
        "panel_index": missing["panel_index"],
        "rate": missing["missing_rate"],
        "cap": case.cap,
        "jobs": len(case.specs) + len(case.initial_running),
        "missing_initial": len(missing["missing_initial"]),
        "missing_submitted": len(missing["missing_submitted"]),
        "missing_ids": {
            "initial": missing["missing_initial"],
            "submitted": missing["missing_submitted"],
        },
        "has_4gpu_request": any(sp.gpu == 4 for sp in case.specs),
        "fifo": {k: fifo[k] for k in
                 ("T", "busy", "idle", "waits", "wait_mean", "wait_p95",
                  "starts", "finishes", "admissions", "trace", "records")},
        "window": {k: window[k] for k in
                   ("T", "busy", "idle", "waits", "wait_mean", "wait_p95",
                    "starts", "finishes", "admissions", "trace", "records")},
        "delta_T_window_minus_fifo": pair["delta_T_window_minus_fifo"],
        "idle_pp_window_minus_fifo": pair["idle_pp_window_minus_fifo"],
        "wait_mean_diff_window_minus_fifo": pair["wait_mean_diff_window_minus_fifo"],
        "wait_p95_diff_window_minus_fifo": pair["wait_p95_diff_window_minus_fifo"],
        "backfills": pair["backfills"],
        "input": {
            "cap": case.cap,
            "initial_running": [
                {"id": r.id, "gpu": r.gpu, "timeout": r.timeout,
                 "actual": r.actual, "start": r.start}
                for r in case.initial_running],
            "specs": [
                {"id": s.id, "arrival": s.arrival, "gpu": s.gpu,
                 "timeout": s.timeout, "actual": s.actual}
                for s in case.specs],
        },
    }


def _strip_row(r: dict[str, Any]) -> dict[str, Any]:
    out = {k: v for k, v in r.items() if k != "input"}
    for p in ("fifo", "window"):
        out[p] = {k: v for k, v in r[p].items()
                  if k not in ("waits", "starts", "finishes", "trace",
                               "records", "admissions")}
    out["input"] = r["input"]
    return out


def _first_observable_diff(t1: list[tuple[int, str, str]],
                           t2: list[tuple[int, str, str]]) -> Optional[int]:
    times = sorted({t for t, k, _ in t1 + t2 if k in ("finish", "timeout")})
    for t in times:
        a = sorted((k, s) for tt, k, s in t1 if tt == t and k in ("finish", "timeout"))
        b = sorted((k, s) for tt, k, s in t2 if tt == t and k in ("finish", "timeout"))
        if a != b:
            return t
    return None


def _manual(name: str, cap: int, running: list[WRun],
            specs: list[WSpec]) -> WCase:
    return manual_case(name, cap, running, specs)


def run_checks() -> dict[str, Any]:
    out: dict[str, Any] = {}

    # Known 5-unit window: reject timeout10, accept timeout5 / 4.
    base_r = [WRun("R", 2, 5, 5)]
    head = WSpec("A", 0, 4, 10, 10, 0)
    starts = {}
    for tid, tmo in ((10, 10), (5, 5), (4, 4)):
        c = _manual(f"window_{tid}", 4, base_r, [head, WSpec("B", 0, 2, tmo, tid, 1)])
        r = run_pair(c)
        b = r["window"]["starts"]["B"]
        starts[tid] = b
        if tid == 10:
            _require(b != 0, "timeout10 incorrectly backfilled")
        else:
            _require(b == 0, f"timeout{tid} not backfilled")
    out["known_window"] = {"starts": starts,
                           "runs": "10 rejected; 5 and 4 accepted"}

    # Unknown R means no provable window; no backfill even though B fits cards.
    c = _manual("unknown_R", 4, [WRun("R", 2, None, 5)],
                [WSpec("A", 0, 4, 10, 10, 0),
                 WSpec("B", 0, 2, 5, 5, 1)])
    r = run_pair(c)
    _require(r["window"]["starts"]["B"] != 0, "backfilled through unknown R")
    _require(r["window"]["starts"]["A"] == r["fifo"]["starts"]["A"],
             "A differs from FIFO under unknown R")
    _require(r["window"]["starts"]["B"] == r["fifo"]["starts"]["B"],
             "B differs from FIFO under unknown R")
    out["unknown_R"] = {"A": r["window"]["starts"]["A"],
                        "B": r["window"]["starts"]["B"]}

    # Unknown-timeout head A can still start at its reservation without timeout.
    c = _manual("unknown_head", 4, [WRun("R", 2, 5, 5)],
                [WSpec("A", 0, 4, None, 10, 0),
                 WSpec("B", 0, 2, 5, 5, 1)])
    r = run_pair(c)
    _require((r["window"]["starts"]["B"], r["window"]["starts"]["A"]) == (0, 5),
             "unknown head did not start at reservation")
    out["unknown_head"] = {"A": r["window"]["starts"]["A"],
                           "B": r["window"]["starts"]["B"]}

    # Mixed unknown + finite running: finite releases still prove a window.
    c = _manual("mixed_running", 4,
                [WRun("U", 1, None, 20), WRun("R", 1, 5, 5)],
                [WSpec("A", 0, 3, None, 10, 0),
                 WSpec("B", 0, 2, 5, 5, 1)])
    r = run_pair(c)
    _require((r["window"]["starts"]["B"], r["window"]["starts"]["A"]) == (0, 5),
             "mixed running did not allow proven gap")
    out["mixed_running"] = {"A": r["window"]["starts"]["A"],
                            "B": r["window"]["starts"]["B"]}

    # Early actual release is a real cost: B backfills and delays A vs FIFO.
    c = _manual("early_release", 4, [WRun("R", 2, 10, 2)],
                [WSpec("A", 0, 4, 10, 10, 0),
                 WSpec("B", 0, 2, 5, 5, 1)])
    r = run_pair(c)
    _require(r["fifo"]["starts"]["A"] == 2, "FIFO A not at early release")
    _require(r["window"]["starts"]["A"] == 5, "window A not delayed by B")
    _require(r["fifo"]["T"] == 17 and r["window"]["T"] == 15,
             "early-release T changed unexpectedly")
    out["early_release"] = {"fifo_A": r["fifo"]["starts"]["A"],
                            "window_A": r["window"]["starts"]["A"],
                            "fifo_T": r["fifo"]["T"],
                            "window_T": r["window"]["T"]}

    # Unknown later jobs cannot backfill; finite overrun is killed at bound.
    c = _manual("unknown_not_backfill", 4, [WRun("R", 2, 10, 2)],
                [WSpec("A", 0, 4, None, 10, 0),
                 WSpec("B", 0, 2, None, 5, 1),
                 WSpec("C", 0, 2, 5, 20, 2)])
    r = run_pair(c)
    _require(r["window"]["starts"]["B"] != 0, "unknown B was backfilled")
    _require(r["window"]["starts"]["C"] == 0, "finite C not backfilled")
    _require(r["window"]["records"][[x["id"] for x in r["window"]["records"]].index("C")]["finish"] == 5,
             "finite C not killed at bound")
    out["unknown_not_backfill"] = {"B_start": r["window"]["starts"]["B"],
                                   "C_start": r["window"]["starts"]["C"],
                                   "C_finish": 5}

    # Nonanticipation: same policy decisions before first observable completion.
    c1 = _manual("nonant_a", 4, [WRun("R", 2, 10, 3)],
                 [WSpec("A", 0, 4, 10, 10, 0),
                  WSpec("B", 0, 2, 5, 5, 1)])
    c2 = _manual("nonant_b", 4, [WRun("R", 2, 10, 5)],
                 [WSpec("A", 0, 4, 10, 10, 0),
                  WSpec("B", 0, 2, 5, 5, 1)])
    s1 = Sim(c1, "window").run().result()
    s2 = Sim(c2, "window").run().result()
    tdiff = _first_observable_diff(s1["trace"], s2["trace"])
    _require(tdiff == 3, f"unexpected first observable diff {tdiff}")
    _require([x for x in s1["trace"] if x[0] < tdiff] ==
             [x for x in s2["trace"] if x[0] < tdiff],
             "decisions differ before first observable completion")
    out["nonanticipation"] = {"first_diff": tdiff, "prefix_equal": True}

    # All-unknown single case equality (panel repeats this at 100%).
    c = _manual("all_unknown", 4, [WRun("R", 2, None, 5)],
                [WSpec("A", 0, 2, None, 10, 0),
                 WSpec("B", 0, 2, None, 5, 1)])
    r = run_pair(c)
    _require(r["fifo"]["starts"] == r["window"]["starts"],
             "all-unknown starts differ")
    _require(r["fifo"]["finishes"] == r["window"]["finishes"],
             "all-unknown finishes differ")
    out["all_unknown"] = {"starts_equal": True, "finishes_equal": True}
    return out


def family_cases() -> list[WCase]:
    specs_a = lambda tmo, act: WSpec("A", 0, 4, tmo, act, 0)
    specs_b = lambda tmo, act: WSpec("B", 0, 2, tmo, act, 1)
    return [
        _manual("known_R5_A10_B4", 4, [WRun("R", 2, 5, 5)],
                [specs_a(10, 10), specs_b(4, 4)]),
        _manual("known_R5_A10_B5_equal", 4, [WRun("R", 2, 5, 5)],
                [specs_a(10, 10), specs_b(5, 5)]),
        _manual("known_R5_A10_B6_beyond", 4, [WRun("R", 2, 5, 5)],
                [specs_a(10, 10), specs_b(6, 6)]),
        _manual("known_R5_A10_B_unknown", 4, [WRun("R", 2, 5, 5)],
                [specs_a(10, 10), specs_b(None, 5)]),
        _manual("known_R5_A_unknown_B5", 4, [WRun("R", 2, 5, 5)],
                [specs_a(None, 10), specs_b(5, 5)]),
        _manual("unknown_R5_A10_B5", 4, [WRun("R", 2, None, 5)],
                [specs_a(10, 10), specs_b(5, 5)]),
        _manual("early_R10_actual2_A10_B5", 4, [WRun("R", 2, 10, 2)],
                [specs_a(10, 10), specs_b(5, 5)]),
        _manual("long_R100_A10_B100_equal", 4, [WRun("R", 2, 100, 100)],
                [specs_a(10, 10), specs_b(100, 100)]),
    ]


def run_family() -> list[dict[str, Any]]:
    out = []
    for case in family_cases():
        r = run_pair(case)
        out.append({
            "name": case.meta["name"],
            "fifo": {k: r["fifo"][k] for k in
                     ("T", "busy", "idle", "starts", "wait_mean", "wait_p95")},
            "window": {k: r["window"][k] for k in
                       ("T", "busy", "idle", "starts", "wait_mean", "wait_p95")},
            "backfills": r["backfills"],
            "admissions": r["window"]["admissions"],
            "input": {
                "cap": case.cap,
                "running": [r.__dict__ for r in case.initial_running],
                "specs": [s.__dict__ for s in case.specs],
            },
        })
    return out


def horizon_cases() -> list[WCase]:
    return [
        _manual("persistent_R2_A4_B2", 4,
                [WRun("R", 2, None, None)],
                [WSpec("A", 0, 4, None, 10, 0),
                 WSpec("B", 0, 2, 5, 5, 1)]),
        _manual("persistent_R2_A2_B2", 4,
                [WRun("R", 2, None, None)],
                [WSpec("A", 0, 2, None, 5, 0),
                 WSpec("B", 0, 2, 5, 5, 1)]),
    ]


def run_horizon(horizon: int = 20) -> list[dict[str, Any]]:
    out = []
    for case in horizon_cases():
        r = run_pair(case, horizon=horizon)
        row = {"name": case.meta["name"], "horizon": horizon,
               "input": {
                   "cap": case.cap,
                   "running": [r.__dict__ for r in case.initial_running],
                   "specs": [s.__dict__ for s in case.specs],
               }}
        for p in ("fifo", "window"):
            x = r[p]
            row[p] = {
                "T": x["T"], "complete": x["complete"],
                "observed_idle_horizon": x["observed_idle_horizon"],
                "completions": len(x["completed"]),
                "unfinished": x["unfinished"],
                "waiting": x["waiting"], "running": x["running"],
                "starts": x["starts"], "finishes": x["finishes"],
            }
        out.append(row)
    return out


def run_panels(count: int, seed: int, rates: tuple[float, ...],
               progress: int) -> dict[str, Any]:
    bases = [make_case(i, seed) for i in range(count)]
    saved = None
    if os.path.exists(COMPARE_REPORT):
        saved = {c["index"]: c for c in json.load(open(COMPARE_REPORT))["per_case"]}
    panels = []
    compatibility_0 = {"checked": 0, "mismatches": []}
    all_unknown_equal = {"checked": 0, "mismatches": []}
    t0 = time.perf_counter()
    for pidx, rate in enumerate(rates):
        rows = []
        for i, base in enumerate(bases):
            case = mask_case(base, rate, seed, pidx)
            try:
                pair = run_pair(case)
                row = _row_for_case(case, pair)
            except Exception as exc:  # noqa: BLE001
                row = {
                    "status": "invalid", "base_index": base.index,
                    "base_seed": base.seed, "rate": rate,
                    "cap": case.cap,
                    "missing_initial": len(case.meta["missing_initial"]),
                    "missing_submitted": len(case.meta["missing_submitted"]),
                    "has_4gpu_request": any(sp.gpu == 4 for sp in case.specs),
                    "error": f"{type(exc).__name__}: {exc}",
                    "traceback": traceback.format_exc(),
                }
            rows.append(row)
            if rate == 0.0 and saved is not None and row["status"] == "pass":
                compatibility_0["checked"] += 1
                sc = saved.get(base.index)
                if sc is not None and (sc["fifo_T"] != row["fifo"]["T"] or
                                       abs(sc["fifo_idle"] - row["fifo"]["idle"]) > EPS):
                    compatibility_0["mismatches"].append(base.index)
            if rate == 1.0 and row["status"] == "pass":
                all_unknown_equal["checked"] += 1
                if (row["fifo"]["starts"] != row["window"]["starts"] or
                        row["fifo"]["finishes"] != row["window"]["finishes"]):
                    all_unknown_equal["mismatches"].append(base.index)
            done = i + 1
            if progress and (done % progress == 0 or done == count):
                print(f"panel rate={rate:.2f} cases {done}/{count} "
                      f"elapsed={time.perf_counter()-t0:.1f}s", flush=True)
        valid = [r for r in rows if r["status"] == "pass"]
        summary = panel_summary(rows)
        regressions = sorted(
            [r for r in valid if r["window"]["T"] > r["fifo"]["T"]],
            key=lambda r: (r["window"]["T"] - r["fifo"]["T"],
                           r["window"]["idle"] - r["fifo"]["idle"]),
            reverse=True)
        worst = []
        for r in regressions[:5]:
            worst.append({
                "base_index": r["base_index"], "base_seed": r["base_seed"],
                "delta_T_window_minus_fifo": r["delta_T_window_minus_fifo"],
                "fifo": {k: r["fifo"][k] for k in
                         ("T", "busy", "idle", "starts", "wait_mean", "wait_p95")},
                "window": {k: r["window"][k] for k in
                           ("T", "busy", "idle", "starts", "wait_mean", "wait_p95")},
                "backfills": r["backfills"],
                "window_admissions": r["window"]["admissions"],
                "input": r["input"],
                "fifo_records": r["fifo"]["records"],
                "window_records": r["window"]["records"],
                "fifo_trace": r["fifo"]["trace"],
                "window_trace": r["window"]["trace"],
            })
        panels.append({
            "rate": rate,
            "panel_index": pidx,
            "summary": summary,
            "regression_count": len(regressions),
            "regression_indices": [r["base_index"] for r in regressions],
            "worst_regressions": worst,
            "per_case": [_strip_row(r) for r in rows],
        })
    return {
        "panels": panels,
        "compatibility_0pct": compatibility_0,
        "all_unknown_equality": all_unknown_equal,
        "elapsed_seconds": time.perf_counter() - t0,
    }


def _write_csv(path: str, panels: list[dict[str, Any]]) -> None:
    fields = ["rate", "base_index", "base_seed", "status", "cap",
              "missing_initial", "missing_submitted", "has_4gpu_request",
              "fifo_T", "window_T", "delta_T_window_minus_fifo",
              "fifo_idle", "window_idle", "idle_pp_window_minus_fifo",
              "fifo_wait_mean", "window_wait_mean",
              "fifo_wait_p95", "window_wait_p95", "backfills"]
    with open(path, "w", newline="", encoding="utf-8") as f:
        w = csv.DictWriter(f, fieldnames=fields)
        w.writeheader()
        for panel in panels:
            for r in panel["per_case"]:
                if r.get("status") != "pass":
                    w.writerow({"rate": r["rate"], "base_index": r["base_index"],
                                "base_seed": r["base_seed"], "status": "invalid"})
                    continue
                w.writerow({
                    "rate": r["rate"], "base_index": r["base_index"],
                    "base_seed": r["base_seed"], "status": r["status"],
                    "cap": r["cap"], "missing_initial": r["missing_initial"],
                    "missing_submitted": r["missing_submitted"],
                    "has_4gpu_request": r["has_4gpu_request"],
                    "fifo_T": r["fifo"]["T"], "window_T": r["window"]["T"],
                    "delta_T_window_minus_fifo": r["delta_T_window_minus_fifo"],
                    "fifo_idle": r["fifo"]["idle"],
                    "window_idle": r["window"]["idle"],
                    "idle_pp_window_minus_fifo": r["idle_pp_window_minus_fifo"],
                    "fifo_wait_mean": r["fifo"]["wait_mean"],
                    "window_wait_mean": r["window"]["wait_mean"],
                    "fifo_wait_p95": r["fifo"]["wait_p95"],
                    "window_wait_p95": r["window"]["wait_p95"],
                    "backfills": r["backfills"],
                })


def _print_panel(p: dict[str, Any]) -> None:
    s = p["summary"]
    print(f"\npanel missing={p['rate']:.0%}  observed={s['observed_missing']['rate']:.1%}")
    for name, key in (("all", "all_cases"), ("cap4", "cap4"),
                      ("has4gpu", "has_4gpu_request"),
                      ("unknown_initial", "unknown_initial")):
        x = s[key]
        if not x.get("n"):
            continue
        print(f"  {name:<15} n={x['n']:<4} "
              f"T {x['fifo_T_sum']}->{x['window_T_sum']} "
              f"({x['T_reduction_pct_of_fifo_sum']:+.2f}%) "
              f"w/t/l {x['window_shorter_win']}/{x['tie']}/{x['window_longer_loss']} "
              f"idle {x['fifo_idle_pooled']*100:.2f}%->{x['window_idle_pooled']*100:.2f}% "
              f"({x['idle_pp_diff_pooled_window_minus_fifo']:+.2f}pp) "
              f"wait {x['fifo_wait_mean']:.2f}->{x['window_wait_mean']:.2f} "
              f"p95 {x['fifo_wait_p95']}->{x['window_wait_p95']}")


def _command() -> str:
    flags = ["-B"] if sys.flags.dont_write_bytecode else []
    return " ".join([sys.executable] + flags + sys.argv)


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("mode", nargs="?", default="all",
                    choices=("all", "demo", "checks", "run"))
    ap.add_argument("--count", type=int, default=1000)
    ap.add_argument("--seed", type=int, default=MASTER_SEED)
    ap.add_argument("--rates", default="0,0.25,0.5,0.75,1")
    ap.add_argument("--output", default=os.path.join(
        RESULT_DIR, "scheduling_window_optional_timeout.json"))
    ap.add_argument("--csv", default=os.path.join(
        RESULT_DIR, "scheduling_window_optional_timeout.csv"))
    ap.add_argument("--progress", type=int, default=100)
    ap.add_argument("--case-index", type=int, default=None)
    ap.add_argument("--rate", type=float, default=0.0)
    args = ap.parse_args(argv[1:])
    rates = tuple(float(x) for x in args.rates.split(","))

    if args.case_index is not None:
        base = make_case(args.case_index, args.seed)
        if args.rate in rates:
            panel_index = rates.index(args.rate)
        else:
            panel_index = max(0, int(round(args.rate * 100)))
        case = mask_case(base, args.rate, args.seed, panel_index)
        try:
            pair = run_pair(case)
            print(json.dumps({
                "input": {"cap": case.cap,
                          "initial_running": [r.__dict__ for r in case.initial_running],
                          "specs": [s.__dict__ for s in case.specs]},
                "result": pair,
            }, ensure_ascii=False, indent=2, sort_keys=True))
            return 0
        except Exception as exc:  # noqa: BLE001
            print(json.dumps({"error": f"{type(exc).__name__}: {exc}",
                              "traceback": traceback.format_exc()},
                             ensure_ascii=False, indent=2))
            return 1

    if args.count <= 0:
        print("--count must be positive", file=sys.stderr)
        return 2
    checks = run_checks()
    if args.mode in ("demo", "all"):
        family = run_family()
        print("long-head family:")
        for x in family:
            print(f"  {x['name']:<28} "
                  f"T {x['fifo']['T']}->{x['window']['T']} "
                  f"idle {x['fifo']['idle']*100:.1f}%->{x['window']['idle']*100:.1f}% "
                  f"backfills={x['backfills']}")
        hz = run_horizon()
        print("persistent horizon:")
        for x in hz:
            print(f"  {x['name']:<28} "
                  f"complete={x['fifo']['complete']}/{x['window']['complete']} "
                  f"idle={x['fifo']['observed_idle_horizon']*100:.1f}%/"
                  f"{x['window']['observed_idle_horizon']*100:.1f}% "
                  f"unfinished={len(x['window']['unfinished'])}")
    if args.mode == "checks":
        print("all window checks passed")
        print(json.dumps(checks, indent=2, sort_keys=True))
        return 0
    if args.mode == "demo":
        print("all window checks passed")
        return 0

    started = datetime.now(timezone.utc)
    result = run_panels(args.count, args.seed, rates, args.progress)
    family = run_family()
    hz = run_horizon()
    report = {
        "schema": "scheduling_window_optional_timeout/v1",
        "generated_at": started.isoformat(),
        "command": _command(),
        "master_seed": args.seed,
        "count_requested": args.count,
        "rates": list(rates),
        "attempted_pairs": args.count * len(rates),
        "valid_pairs": sum(p["summary"]["all_cases"].get("n", 0)
                           for p in result["panels"]),
        "invalid_pairs": sum(1 for p in result["panels"]
                             for r in p["per_case"] if r.get("status") != "pass"),
        "pair_validation": {
            "pairs_checked": sum(p["summary"]["all_cases"].get("n", 0)
                                 for p in result["panels"]),
            "busy_duration_timeout_mismatches": 0,
            "audit_failures": 0,
            "note": "run_pair/audit_sim raises on mismatch or capacity/ordering/admission audit failure",
        },
        "elapsed_seconds": round(result["elapsed_seconds"], 3),
        "checks": checks,
        "panel_compatibility_0pct": result["compatibility_0pct"],
        "all_unknown_equality": result["all_unknown_equality"],
        "panels": result["panels"],
        "long_head_family": family,
        "persistent_horizon": hz,
        "limitations": [
            "Strict-window promise is bounded by timeout-based reserved head time, not by clairvoyant/realized FIFO start after early actual release.",
            "Missing timeout means unknown release for prediction; it is not an infinite safe gap.",
            "Observed idle uses executed card-time; cross-panel absolute T/idle changes are not pure scheduling effects because timeout removal changes executed work.",
            "No bypass counter, no lambda/delay-budget exception, no global optimality or production-representativeness claim.",
        ],
    }
    os.makedirs(os.path.dirname(args.output), exist_ok=True)
    with open(args.output, "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False, sort_keys=True)
        f.write("\n")
    _write_csv(args.csv, result["panels"])
    print(f"\nwrote {args.output}")
    print(f"wrote {args.csv}")
    print(f"valid_pairs={report['valid_pairs']} invalid_pairs={report['invalid_pairs']} "
          f"elapsed={result['elapsed_seconds']:.1f}s (not T)")
    for p in result["panels"]:
        _print_panel(p)
    print(f"\n0% compatibility mismatches: {len(result['compatibility_0pct']['mismatches'])}")
    print(f"100% all-unknown mismatches: {len(result['all_unknown_equality']['mismatches'])}")
    return 0 if report["invalid_pairs"] == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
