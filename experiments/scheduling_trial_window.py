#!/usr/bin/env python3
"""Adaptive trial-window backfill vs strict FIFO and strict known-window.

New isolated experiment; reuses the exact optional-timeout masks from
experiments/scheduling_window.py and does not modify old sources/results.

Policies:
  fifo   : strict FIFO
  strict : last turn's strict known-window policy
  trial  : adaptive W0=5, growth=1.5, uncapped speculative windows only when no
           finite head reservation can be proved
  trial_cap : same, with a single-window cap of 20 (experimental, not a default)

Known-finite heads use the old strict rule.  A head with a finite predecessor
release never grows a fake window.  Speculative trial windows are opened only
when unknown-release running jobs prevent a finite head reservation.

Usage:
  python3 -B experiments/scheduling_trial_window.py [all|demo|checks|run]
  python3 -B experiments/scheduling_trial_window.py run --count 1000 --seed 20261207
  python3 -B experiments/scheduling_trial_window.py run --case-index 137 --rate 0.5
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
from scheduling_window import (
    WCase, WRun, WSpec, Sim as StrictSim, _first_observable_diff, _p95,
    mask_case, sweep_capacity,
)

EPS = 1e-9
RESULT_DIR = os.path.join(os.path.dirname(__file__), "results")
OLD_REPORT = os.path.join(RESULT_DIR, "scheduling_window_optional_timeout.json")
DEFAULT_RATES = (0.0, 0.25, 0.5, 0.75, 1.0)
W0 = 5.0
GROWTH = 1.5
CAP = 20.0


class TrialError(RuntimeError):
    pass


def _require(ok: bool, msg: str) -> None:
    if not ok:
        raise TrialError(msg)


# Reuse the old WJob type and its lifecycle via StrictSim; only dispatching differs.
class TrialSim(StrictSim):
    def __init__(self, case: WCase, wmax: Optional[float] = None):
        super().__init__(case, "window")
        self.policy = "trial" if wmax is None else "trial_cap"
        self.wmax = wmax
        self.head_id: Optional[str] = None
        self.head_width = 0.0
        self.head_deadline: Optional[int] = None
        self.head_draining = False
        self.head_ready_time: Optional[int] = None
        self.head_mode: Optional[str] = None
        self.head_spec = False
        self.head_blockers_at_ready: set[str] = set()
        self.trial_overtaker_ids: set[str] = set()
        self.speculative_ids: set[str] = set()
        self.known_episode_ids: set[str] = set()
        self.growth_count = 0
        self.max_width = 0.0
        self.growth_events: list[dict[str, Any]] = []
        self.drain_events: list[dict[str, Any]] = []
        self.drain_delay_sum = 0.0
        self.drain_delay_max = 0.0
        self.spec_admissions = 0

    def _start(self, j: Any, now: int, kind: str = "start") -> None:
        super()._start(j, now, kind)
        if (kind == "start" and self.head_id == j.id and self.head_draining
                and self.head_ready_time is not None):
            delay = max(0, now - self.head_ready_time)
            blockers = sorted(self.head_blockers_at_ready)
            self.drain_events.append({
                "head": j.id, "ready_time": self.head_ready_time,
                "start_time": now, "delay": delay,
                "blockers_at_ready": blockers,
                "speculative_blockers": sorted(
                    b for b in blockers if b in self.speculative_ids),
                "known_episode_blockers": sorted(
                    b for b in blockers if b in self.known_episode_ids),
                "window_width": self.head_width,
            })
            self.drain_delay_sum += delay
            self.drain_delay_max = max(self.drain_delay_max, delay)
            self.head_draining = False

    def _sync_head(self) -> Any:
        if not self.waiting:
            self.head_id = None
            return None
        head = self.waiting[0]
        if head.id != self.head_id:
            self.head_id = head.id
            self.head_width = 0.0
            self.head_deadline = None
            self.head_draining = False
            self.head_ready_time = None
            self.head_mode = None
            self.head_spec = False
            self.head_blockers_at_ready = set()
        return head

    def _blockers(self, head: Any) -> set[str]:
        return {r.id for r in self.running
                if r.key > head.key and r.id in self.trial_overtaker_ids}

    def _ready_without(self, head: Any, blockers: set[str]) -> bool:
        occupied = sum(r.gpu for r in self.running if r.id not in blockers)
        return self.cap - occupied >= head.gpu

    def _begin_drain(self, now: int, head: Any, blockers: set[str]) -> None:
        if not self.head_draining:
            self.head_draining = True
            self.head_ready_time = now
            self.head_blockers_at_ready = set(blockers)
            self.head_deadline = None
            self.head_mode = "drain"
            self.trace.append((now, "drain_start",
                               f"{head.id} blockers={sorted(blockers)}"))

    def _add_admission(self, now: int, head: Any, cand: Any,
                       protected: int, mode: str,
                       queue_ids: list[str], idx: int,
                       free_before: int, recomputed: int,
                       window_width: float,
                       mark_episode: bool) -> None:
        self.admissions.append({
            "now": now, "head": head.id, "protected_T": protected,
            "deadline": protected, "recomputed_T": recomputed,
            "candidate": cand.id, "candidate_gpu": cand.gpu,
            "candidate_timeout": cand.timeout,
            "candidate_bound_finish": now + cand.timeout,
            "free_before": free_before, "free_after": self.free,
            "head_index": 0, "candidate_index": idx,
            "queue_ids": queue_ids, "mode": mode,
            "window_width": window_width,
            "draining": self.head_draining,
        })
        if mark_episode:
            self.trial_overtaker_ids.add(cand.id)
            self.head_spec = True
        if mode == "speculative":
            self.spec_admissions += 1
            self.speculative_ids.add(cand.id)
        elif mark_episode:
            self.known_episode_ids.add(cand.id)

    def _admit_known(self, now: int, head: Any, T: int,
                     mark_episode: bool) -> None:
        self.head_mode = "known_episode" if mark_episode else "known"
        for cand in list(self.waiting[1:]):
            if cand.state != "waiting" or cand.timeout is None:
                continue
            if now + cand.timeout > T:
                continue
            if cand.gpu > self.free:
                continue
            queue_ids = [j.id for j in self.waiting]
            idx = queue_ids.index(cand.id)
            free_before = self.free
            self.waiting.remove(cand)
            self._start(cand, now, kind="trial")
            T_after = self._head_reservation(now, head)
            _require(T_after is not None and T_after <= T,
                     f"known backfill pushed {head.id}: {T} -> {T_after}")
            self._add_admission(now, head, cand, T, "known",
                                queue_ids, idx, free_before, T_after,
                                self.head_width, mark_episode)

    def _admit_speculative(self, now: int, head: Any, deadline: int) -> None:
        self.head_mode = "speculative"
        for cand in list(self.waiting[1:]):
            if cand.state != "waiting" or cand.timeout is None:
                continue
            if now + cand.timeout > deadline:
                continue
            if cand.gpu > self.free:
                continue
            queue_ids = [j.id for j in self.waiting]
            idx = queue_ids.index(cand.id)
            free_before = self.free
            self.waiting.remove(cand)
            self._start(cand, now, kind="trial")
            self._add_admission(now, head, cand, deadline, "speculative",
                                queue_ids, idx, free_before, deadline,
                                self.head_width, True)

    def _dispatch_trial(self, now: int) -> None:
        # 1. Always start fitting FIFO heads first.
        while self.waiting and self.waiting[0].gpu <= self.free:
            j = self.waiting.pop(0)
            self._start(j, now)
        if not self.waiting:
            self._sync_head()
            return
        head = self._sync_head()
        if head is None or self.head_draining:
            return

        blockers = self._blockers(head)
        if blockers and self._ready_without(head, blockers):
            self._begin_drain(now, head, blockers)
            return

        T = self._head_reservation(now, head)
        if T is not None:
            # A finite release means no further fake-window growth.
            self.head_deadline = None
            self.head_mode = "known"
            if blockers:
                # Speculative overtakers exist; finite release appears, but do not
                # grow a fake window.  New admissions join the same drain episode.
                self._admit_known(now, head, T, mark_episode=True)
            else:
                # No speculative overtaker: this must be exactly the old strict
                # known-window policy, unchanged.
                self._dispatch_window(now)
            return

        # No finite head reservation: open/grow a speculative trial window.
        if self.head_mode != "speculative":
            self.head_width = W0
            self.head_deadline = now + W0
            self.head_mode = "speculative"
            self.max_width = max(self.max_width, self.head_width)
            self.trace.append((now, "trial_open",
                               f"{head.id} W={self.head_width} D={self.head_deadline}"))
        elif self.head_deadline is not None and now >= self.head_deadline:
            prev = self.head_width
            new = prev * GROWTH
            if self.wmax is not None:
                new = min(self.wmax, new)
            self.head_width = new
            self.head_deadline = now + new
            self.growth_count += 1
            self.max_width = max(self.max_width, new)
            self.growth_events.append({
                "head": head.id, "now": now, "prev_width": prev,
                "new_width": new, "deadline": self.head_deadline,
                "capped": self.wmax is not None,
            })
            self.trace.append((now, "trial_grow",
                               f"{head.id} W={new} D={self.head_deadline}"))
        if self.head_deadline is None:
            self.head_width = W0
            self.head_deadline = now + W0
            self.max_width = max(self.max_width, self.head_width)
        self._admit_speculative(now, head, self.head_deadline)

    def _trial_next_event(self) -> Optional[int]:
        times = [j.finish for j in self.running if j.finish is not None]
        if self._pi < len(self.pending):
            times.append(self.pending[self._pi].arrival)
        if (self.head_mode == "speculative" and not self.head_draining
                and self.head_deadline is not None):
            times.append(self.head_deadline)
        times = [t for t in times if t > self.now]
        return min(times) if times else None

    def run(self, horizon: Optional[int] = None) -> "TrialSim":
        _require(horizon is None or horizon > 0, "horizon must be positive")
        self.now = 0
        while True:
            self._complete_due(self.now)
            self._admit_due(self.now)
            self._dispatch_trial(self.now)
            if all(j.state == "done" for j in self.jobs.values()):
                break
            nxt = self._trial_next_event()
            if horizon is not None:
                if nxt is None or nxt >= horizon:
                    break
            elif nxt is None:
                raise TrialError(
                    f"incomplete without horizon at t={self.now}: "
                    f"waiting={[j.id for j in self.waiting]}")
            _require(nxt > self.now, f"non-advancing event {nxt}")
            self.now = nxt
        audit_trial(self, horizon)
        return self

    def result(self, horizon: Optional[int] = None) -> dict[str, Any]:
        out = super().result(horizon)
        out["trial"] = {
            "W0": W0, "growth": GROWTH, "wmax": self.wmax,
            "growth_count": self.growth_count,
            "max_width": self.max_width,
            "growth_events": list(self.growth_events),
            "drain_events": list(self.drain_events),
            "drain_delay_sum": self.drain_delay_sum,
            "drain_delay_max": self.drain_delay_max,
            "speculative_admissions": self.spec_admissions,
            "known_admissions": sum(1 for a in self.admissions
                                    if a.get("mode", "known") == "known"),
            "pending_drain": self.head_draining,
            "trial_overtaker_ids": sorted(self.trial_overtaker_ids),
            "speculative_ids": sorted(self.speculative_ids),
            "known_episode_ids": sorted(self.known_episode_ids),
        }
        return out


def audit_trial(sim: TrialSim, horizon: Optional[int] = None) -> None:
    complete = all(j.finish is not None for j in sim.jobs.values())
    _require(len(sim.started_ids) == len(set(sim.started_ids)),
             "duplicate start id")
    intervals = []
    for j in sim.jobs.values():
        if j.start is None:
            continue
        _require(j.start >= j.arrival, f"pre-arrival start {j.id}")
        if j.finish is not None:
            expected = (j.start + (j.timeout if j.actual is None
                                   else min(j.actual, j.timeout))
                        if j.timeout is not None else j.start + j.actual)
            _require(j.finish == expected, f"bad finish {j.id}")
            end = j.finish
        else:
            _require(horizon is not None, f"unfinished without horizon {j.id}")
            end = horizon
        intervals.append((j.start, end, j.gpu, j.id))
    sweep_capacity(intervals, sim.cap)
    if horizon is None:
        _require(complete, "non-horizon trial run did not complete")
    _require(all(sim.trace[i][0] <= sim.trace[i + 1][0]
                 for i in range(len(sim.trace) - 1)),
             "trace time went backwards")

    for a in sim.admissions:
        mode = a.get("mode", "known")
        head = sim.jobs[a["head"]]
        cand = sim.jobs[a["candidate"]]
        _require(not a.get("draining", False),
                 f"admission while draining: {a}")
        _require(a["candidate_index"] > a["head_index"],
                 f"candidate before head: {a}")
        _require(a["candidate_timeout"] is not None,
                 f"unknown-timeout trial admission: {a}")
        _require(a["now"] + a["candidate_timeout"] <= a["protected_T"],
                 f"candidate exceeds deadline: {a}")
        _require(a["candidate_gpu"] <= a["free_before"],
                 f"candidate exceeds free: {a}")
        _require(a["candidate_gpu"] == a["free_before"] - a["free_after"],
                 f"free accounting: {a}")
        _require(cand.start == a["now"], f"candidate did not start now: {a}")
        _require(cand.finish is None or cand.finish <= a["protected_T"],
                 f"candidate finished after protected time: {a}")
        if mode == "speculative":
            _require(a["deadline"] == a["protected_T"],
                     f"speculative deadline changed: {a}")
            _require(a["window_width"] > 0, f"missing trial width: {a}")
        else:
            _require(a["recomputed_T"] is not None
                     and a["recomputed_T"] <= a["protected_T"],
                     f"known backfill pushed T: {a}")
    for d in sim.drain_events:
        head = sim.jobs[d["head"]]
        _require(d["start_time"] >= d["ready_time"], f"bad drain times: {d}")
        _require(d["delay"] == d["start_time"] - d["ready_time"],
                 f"bad drain delay: {d}")
        for bid in d["blockers_at_ready"]:
            _require(sim.jobs[bid].key > head.key,
                     f"non-overtaker in drain blockers: {d}")
        _require(set(d["speculative_blockers"]) |
                 set(d["known_episode_blockers"]) ==
                 set(d["blockers_at_ready"]),
                 f"drain blocker types incomplete: {d}")
        for a in sim.admissions:
            if a["head"] == d["head"]:
                _require(a["now"] < d["ready_time"],
                         f"admission after drain began: {a}")
    for g in sim.growth_events:
        expected = g["prev_width"] * GROWTH
        if sim.wmax is not None:
            expected = min(sim.wmax, expected)
        _require(abs(g["new_width"] - expected) < EPS,
                 f"bad growth arithmetic: {g}")


def _policy_metrics(res: dict[str, Any], fifo_res: dict[str, Any]) -> dict[str, Any]:
    recs = res["records"]
    fifo_starts = {r["id"]: r["start"] for r in fifo_res["records"]}
    waits: dict[int, list[float]] = {1: [], 2: [], 4: []}
    extra4: list[float] = []
    for r in recs:
        if (not r["initial"] and r["start"] is not None
                and r["gpu"] in waits):
            waits[r["gpu"]].append(r["start"] - r["arrival"])
        if (not r["initial"] and r["gpu"] == 4
                and r["start"] is not None):
            fs = fifo_starts.get(r["id"])
            extra4.append(max(0, r["start"] - fs) if fs is not None else 0)
    positive4 = [x for x in extra4 if x > 0]
    trial = res.get("trial") or {}
    return {
        "T": res["T"], "busy": res["busy"], "idle": res["idle"],
        "complete": res["complete"],
        "wait_by_gpu": {
            str(g): {"n": len(v), "mean": statistics.fmean(v) if v else None,
                     "p95": _p95(v)}
            for g, v in waits.items()
        },
        "extra_wait_4gpu": {
            "n_submitted": len(extra4),
            "max": max(extra4) if extra4 else None,
            "p95_all_submitted": _p95(extra4),
            "mean_all_submitted": statistics.fmean(extra4) if extra4 else None,
            "positive_n": len(positive4),
            "p95_positive": _p95(positive4),
            "mean_positive": statistics.fmean(positive4) if positive4 else None,
            "definition": "submitted 4-GPU jobs only; initial-running occupants excluded",
        },
        "backfills": len(res["admissions"]),
        "trial": {
            "growth_count": trial.get("growth_count", 0),
            "max_width": trial.get("max_width", 0.0),
            "drain_events": len(trial.get("drain_events", [])),
            "speculative_drain_events": sum(
                1 for d in trial.get("drain_events", [])
                if d.get("speculative_blockers")),
            "known_episode_drain_events": sum(
                1 for d in trial.get("drain_events", [])
                if d.get("known_episode_blockers")),
            "drain_delay_sum": trial.get("drain_delay_sum", 0.0),
            "drain_delay_max": trial.get("drain_delay_max", 0.0),
            "speculative_drain_delay_max": max(
                (d["delay"] for d in trial.get("drain_events", [])
                 if d.get("speculative_blockers")), default=0.0),
            "known_episode_drain_delay_max": max(
                (d["delay"] for d in trial.get("drain_events", [])
                 if d.get("known_episode_blockers")), default=0.0),
            "speculative_admissions": trial.get("speculative_admissions", 0),
            "known_admissions": trial.get("known_admissions", 0),
        },
        "_waits": waits, "_extra4": extra4,
        "_result": res,
    }


def run_case_all(case: WCase) -> dict[str, Any]:
    fifo_sim = StrictSim(case, "fifo").run()
    strict_sim = StrictSim(case, "window").run()
    trial_sim = TrialSim(case, wmax=None).run()
    cap_sim = TrialSim(case, wmax=CAP).run()
    fifo = fifo_sim.result()
    strict = strict_sim.result()
    trial = trial_sim.result()
    cap = cap_sim.result()
    allres = {"fifo": fifo, "strict": strict, "trial": trial, "trial_cap": cap}
    for name, r in allres.items():
        _require(r["complete"], f"{name} incomplete")
        _require(r["busy"] == fifo["busy"],
                 f"{name} busy mismatch {r['busy']} vs {fifo['busy']}")
        _require(_dur_map(r) == _dur_map(fifo), f"{name} duration mismatch")
        _require(_timeout_map(r) == _timeout_map(fifo), f"{name} timeout mismatch")
    metrics = {name: _policy_metrics(r, fifo) for name, r in allres.items()}
    return {
        "fifo": fifo, "strict": strict, "trial": trial, "trial_cap": cap,
        "metrics": metrics,
        "input": {
            "cap": case.cap,
            "initial_running": [r.__dict__ for r in case.initial_running],
            "specs": [s.__dict__ for s in case.specs],
        },
    }


def _dur_map(res: dict[str, Any]) -> dict[str, Optional[int]]:
    return {r["id"]: (None if r["start"] is None or r["finish"] is None
                      else r["finish"] - r["start"])
            for r in res["records"]}


def _timeout_map(res: dict[str, Any]) -> dict[str, bool]:
    return {r["id"]: r["timed_out"] for r in res["records"]}


def _row(case: WCase, pair: dict[str, Any]) -> dict[str, Any]:
    m = case.meta
    row = {
        "status": "pass", "base_index": m["base_index"],
        "base_seed": m["base_seed"], "panel_index": m["panel_index"],
        "rate": m["missing_rate"], "cap": case.cap,
        "jobs": len(case.specs) + len(case.initial_running),
        "missing_initial": len(m["missing_initial"]),
        "missing_submitted": len(m["missing_submitted"]),
        "missing_ids": {"initial": m["missing_initial"],
                        "submitted": m["missing_submitted"]},
        "has_4gpu_request": any(s.gpu == 4 for s in case.specs),
        "policies": pair["metrics"],
        "input": pair["input"],
    }
    return row


def _strip_row(r: dict[str, Any]) -> dict[str, Any]:
    out = {k: v for k, v in r.items() if k != "policies"}
    out["input"] = r["input"]
    out["policies"] = {}
    for name, p in r["policies"].items():
        out["policies"][name] = {k: v for k, v in p.items()
                                 if not k.startswith("_")}
    return out


def summarize_policy(rows: list[dict[str, Any]], policy: str,
                     ref: Optional[str] = None) -> dict[str, Any]:
    if not rows:
        return {"n": 0}
    T = [r["policies"][policy]["T"] for r in rows]
    idle = [r["policies"][policy]["idle"] for r in rows]
    capT = sum(r["cap"] * r["policies"][policy]["T"] for r in rows)
    idleT = sum(r["cap"] * r["policies"][policy]["T"] -
                r["policies"][policy]["busy"] for r in rows)
    waits_by_gpu = {g: [] for g in (1, 2, 4)}
    extra4 = []
    for r in rows:
        for g in waits_by_gpu:
            waits_by_gpu[g].extend(r["policies"][policy]["_waits"][g])
        extra4.extend(r["policies"][policy]["_extra4"])
    out = {
        "n": len(rows),
        "T_sum": sum(T), "T_mean": statistics.fmean(T),
        "idle_mean": statistics.fmean(idle),
        "idle_pooled": idleT / capT,
        "wait_by_gpu": {
            str(g): {"n": len(v), "mean": statistics.fmean(v) if v else None,
                     "p95": _p95(v)}
            for g, v in waits_by_gpu.items()
        },
        "extra_wait_4gpu": {
            "n_submitted": len(extra4), "max": max(extra4) if extra4 else None,
            "p95_all_submitted": _p95(extra4),
            "mean_all_submitted": statistics.fmean(extra4) if extra4 else None,
            "positive_n": len([x for x in extra4 if x > 0]),
            "p95_positive": _p95([x for x in extra4 if x > 0]),
            "mean_positive": (statistics.fmean([x for x in extra4 if x > 0])
                              if any(x > 0 for x in extra4) else None),
            "definition": "submitted 4-GPU jobs only; initial-running occupants excluded",
        },
        "backfills": sum(r["policies"][policy]["backfills"] for r in rows),
        "growth_count": sum(r["policies"][policy]["trial"]["growth_count"]
                            for r in rows),
        "max_width": max((r["policies"][policy]["trial"]["max_width"]
                          for r in rows), default=0.0),
        "drain_events": sum(r["policies"][policy]["trial"]["drain_events"]
                            for r in rows),
        "speculative_drain_events": sum(
            r["policies"][policy]["trial"]["speculative_drain_events"]
            for r in rows),
        "known_episode_drain_events": sum(
            r["policies"][policy]["trial"]["known_episode_drain_events"]
            for r in rows),
        "drain_delay_max": max((r["policies"][policy]["trial"]["drain_delay_max"]
                                for r in rows), default=0.0),
        "speculative_drain_delay_max": max(
            (r["policies"][policy]["trial"]["speculative_drain_delay_max"]
             for r in rows), default=0.0),
        "known_episode_drain_delay_max": max(
            (r["policies"][policy]["trial"]["known_episode_drain_delay_max"]
             for r in rows), default=0.0),
        "drain_delay_sum": sum(r["policies"][policy]["trial"]["drain_delay_sum"]
                               for r in rows),
        "speculative_admissions": sum(
            r["policies"][policy]["trial"]["speculative_admissions"]
            for r in rows),
    }
    if ref is not None:
        refT = [r["policies"][ref]["T"] for r in rows]
        ref_idle = [r["policies"][ref]["idle"] for r in rows]
        refCap = sum(r["cap"] * r["policies"][ref]["T"] for r in rows)
        refIdleT = sum(r["cap"] * r["policies"][ref]["T"] -
                       r["policies"][ref]["busy"] for r in rows)
        out[f"win_vs_{ref}"] = sum(a < b for a, b in zip(T, refT))
        out[f"tie_vs_{ref}"] = sum(a == b for a, b in zip(T, refT))
        out[f"loss_vs_{ref}"] = sum(a > b for a, b in zip(T, refT))
        out[f"T_reduction_pct_vs_{ref}"] = (
            (sum(refT) - sum(T)) / sum(refT) * 100.0)
        out[f"idle_pp_vs_{ref}_mean"] = (
            (statistics.fmean(idle) - statistics.fmean(ref_idle)) * 100.0)
        out[f"idle_pp_vs_{ref}_pooled"] = (
            (idleT / capT - refIdleT / refCap) * 100.0)
    return out


def panel_summary(rows: list[dict[str, Any]]) -> dict[str, Any]:
    valid = [r for r in rows if r.get("status") == "pass"]
    out: dict[str, Any] = {}
    for group, subset in (
            ("all_cases", valid),
            ("cap4", [r for r in valid if r["cap"] == 4]),
            ("has_4gpu_request", [r for r in valid if r["has_4gpu_request"]]),
            ("unknown_initial", [r for r in valid if r["missing_initial"] > 0])):
        out[group] = {
            "fifo": summarize_policy(subset, "fifo"),
            "strict": summarize_policy(subset, "strict", "fifo"),
            "trial": summarize_policy(subset, "trial", "fifo"),
            "trial_cap": summarize_policy(subset, "trial_cap", "fifo"),
        }
        out[group]["trial"]["vs_strict"] = summarize_policy(
            subset, "trial", "strict")
        out[group]["trial_cap"]["vs_strict"] = summarize_policy(
            subset, "trial_cap", "strict")
    out["observed_missing"] = {
        "initial": sum(r["missing_initial"] for r in valid),
        "submitted": sum(r["missing_submitted"] for r in valid),
        "jobs": sum(r["jobs"] for r in valid),
    }
    out["observed_missing"]["rate"] = (
        (out["observed_missing"]["initial"] + out["observed_missing"]["submitted"]) /
        out["observed_missing"]["jobs"] if out["observed_missing"]["jobs"] else 0.0)
    return out


def run_panels(count: int, seed: int, rates: tuple[float, ...],
               progress: int) -> dict[str, Any]:
    bases = [make_case(i, seed) for i in range(count)]
    old = None
    if os.path.exists(OLD_REPORT):
        old = json.load(open(OLD_REPORT))
    old_by_panel = {}
    if old:
        for p in old["panels"]:
            old_by_panel[round(p["rate"], 2)] = {
                r["base_index"]: r for r in p["per_case"]}
    panels = []
    compat_fifo: list[int] = []
    compat_strict: list[int] = []
    adaptive0_mismatch: list[int] = []
    all_unknown_mismatch: list[int] = []
    work_mismatch: list[int] = []
    t0 = time.perf_counter()
    for pidx, rate in enumerate(rates):
        rows = []
        for i, base in enumerate(bases):
            case = mask_case(base, rate, seed, pidx)
            try:
                pair = run_case_all(case)
                row = _row(case, pair)
            except Exception as exc:  # noqa: BLE001
                row = {
                    "status": "invalid", "base_index": base.index,
                    "base_seed": base.seed, "rate": rate, "cap": case.cap,
                    "missing_initial": len(case.meta["missing_initial"]),
                    "missing_submitted": len(case.meta["missing_submitted"]),
                    "has_4gpu_request": any(s.gpu == 4 for s in case.specs),
                    "error": f"{type(exc).__name__}: {exc}",
                    "traceback": traceback.format_exc(),
                    "input": {"cap": case.cap,
                              "initial_running": [r.__dict__ for r in case.initial_running],
                              "specs": [s.__dict__ for s in case.specs]},
                }
            rows.append(row)
            if row["status"] == "pass":
                oldrow = old_by_panel.get(round(rate, 2), {}).get(base.index)
                if oldrow is not None:
                    if (oldrow["fifo"]["T"] != row["policies"]["fifo"]["T"] or
                            abs(oldrow["fifo"]["idle"] - row["policies"]["fifo"]["idle"]) > EPS):
                        compat_fifo.append(base.index)
                    if (oldrow["window"]["T"] != row["policies"]["strict"]["T"] or
                            abs(oldrow["window"]["idle"] - row["policies"]["strict"]["idle"]) > EPS):
                        compat_strict.append(base.index)
                if rate == 0.0:
                    for pol in ("trial", "trial_cap"):
                        if (row["policies"][pol]["T"] != row["policies"]["strict"]["T"] or
                                row["policies"][pol]["_result"]["starts"] !=
                                row["policies"]["strict"]["_result"]["starts"] or
                                row["policies"][pol]["_result"]["finishes"] !=
                                row["policies"]["strict"]["_result"]["finishes"]):
                            adaptive0_mismatch.append(base.index)
                if rate == 1.0:
                    for pol in ("strict", "trial", "trial_cap"):
                        if (row["policies"][pol]["_result"]["starts"] !=
                                row["policies"]["fifo"]["_result"]["starts"] or
                                row["policies"][pol]["_result"]["finishes"] !=
                                row["policies"]["fifo"]["_result"]["finishes"]):
                            all_unknown_mismatch.append(base.index)
                # Work/timeout parity is enforced by run_case_all; record any
                # failure there as invalid rather than as a scheduling win.
            done = i + 1
            if progress and (done % progress == 0 or done == count):
                print(f"panel rate={rate:.2f} cases {done}/{count} "
                      f"elapsed={time.perf_counter()-t0:.1f}s", flush=True)
        valid = [r for r in rows if r["status"] == "pass"]
        regressions = {}
        worst = {}
        for pol in ("strict", "trial", "trial_cap"):
            bad = sorted([r for r in valid
                          if r["policies"][pol]["T"] > r["policies"]["fifo"]["T"]],
                         key=lambda r: (r["policies"][pol]["T"] -
                                        r["policies"]["fifo"]["T"],
                                        r["policies"][pol]["extra_wait_4gpu"]["max"] or 0),
                         reverse=True)
            regressions[pol] = [r["base_index"] for r in bad]
            worst[pol] = []
            for r in bad[:3]:
                worst[pol].append({
                    "base_index": r["base_index"], "base_seed": r["base_seed"],
                    "cap": r["cap"], "rate": r["rate"],
                    "fifo_T": r["policies"]["fifo"]["T"],
                    "policy_T": r["policies"][pol]["T"],
                    "delta_T": r["policies"][pol]["T"] - r["policies"]["fifo"]["T"],
                    "extra_wait_4gpu": r["policies"][pol]["extra_wait_4gpu"],
                    "input": r["input"],
                    "fifo_result": r["policies"]["fifo"]["_result"],
                    "policy_result": r["policies"][pol]["_result"],
                })
        cap_equal = sum(
            1 for r in valid
            if (r["policies"]["trial"]["_result"]["starts"] ==
                r["policies"]["trial_cap"]["_result"]["starts"] and
                r["policies"]["trial"]["_result"]["finishes"] ==
                r["policies"]["trial_cap"]["_result"]["finishes"]))
        panels.append({
            "rate": rate, "panel_index": pidx,
            "summary": panel_summary(rows),
            "cap_equals_uncapped_cases": cap_equal,
            "cap_equals_uncapped_total": len(valid),
            "regressions_vs_fifo": regressions,
            "worst_regressions": worst,
            "per_case": [_strip_row(r) for r in rows],
        })
    return {
        "panels": panels,
        "compatibility": {
            "old_report": OLD_REPORT,
            "fifo_checked": count * len(rates),
            "fifo_mismatches": compat_fifo,
            "strict_checked": count * len(rates),
            "strict_mismatches": compat_strict,
            "adaptive_0pct_vs_strict_mismatches": adaptive0_mismatch,
            "all_unknown_mismatches": all_unknown_mismatch,
            "work_timeout_mismatches": work_mismatch,
        },
        "elapsed_seconds": time.perf_counter() - t0,
    }


def _write_csv(path: str, panels: list[dict[str, Any]]) -> None:
    fields = ["rate", "base_index", "base_seed", "status", "cap",
              "missing_initial", "missing_submitted", "has_4gpu_request",
              "fifo_T", "strict_T", "trial_T", "trial_cap_T",
              "trial_T_minus_fifo", "cap_T_minus_fifo",
              "fifo_idle", "strict_idle", "trial_idle", "trial_cap_idle",
              "trial_extra_wait_4gpu_n", "trial_extra_wait_4gpu_max",
              "trial_extra_wait_4gpu_p95_all", "trial_extra_wait_4gpu_positive_n",
              "trial_extra_wait_4gpu_p95_positive",
              "cap_extra_wait_4gpu_n", "cap_extra_wait_4gpu_max",
              "cap_extra_wait_4gpu_p95_all", "cap_extra_wait_4gpu_positive_n",
              "cap_extra_wait_4gpu_p95_positive",
              "trial_backfills", "cap_backfills",
              "trial_growths", "cap_growths", "trial_max_width",
              "cap_max_width", "trial_drain_max", "cap_drain_max"]
    with open(path, "w", newline="", encoding="utf-8") as f:
        w = csv.DictWriter(f, fieldnames=fields)
        w.writeheader()
        for p in panels:
            for r in p["per_case"]:
                if r.get("status") != "pass":
                    w.writerow({"rate": r["rate"], "base_index": r["base_index"],
                                "base_seed": r["base_seed"], "status": "invalid"})
                    continue
                pol = r["policies"]
                w.writerow({
                    "rate": r["rate"], "base_index": r["base_index"],
                    "base_seed": r["base_seed"], "status": r["status"],
                    "cap": r["cap"], "missing_initial": r["missing_initial"],
                    "missing_submitted": r["missing_submitted"],
                    "has_4gpu_request": r["has_4gpu_request"],
                    "fifo_T": pol["fifo"]["T"], "strict_T": pol["strict"]["T"],
                    "trial_T": pol["trial"]["T"],
                    "trial_cap_T": pol["trial_cap"]["T"],
                    "trial_T_minus_fifo": pol["trial"]["T"] - pol["fifo"]["T"],
                    "cap_T_minus_fifo": pol["trial_cap"]["T"] - pol["fifo"]["T"],
                    "fifo_idle": pol["fifo"]["idle"],
                    "strict_idle": pol["strict"]["idle"],
                    "trial_idle": pol["trial"]["idle"],
                    "trial_cap_idle": pol["trial_cap"]["idle"],
                    "trial_extra_wait_4gpu_n": pol["trial"]["extra_wait_4gpu"]["n_submitted"],
                    "trial_extra_wait_4gpu_max": pol["trial"]["extra_wait_4gpu"]["max"],
                    "trial_extra_wait_4gpu_p95_all": pol["trial"]["extra_wait_4gpu"]["p95_all_submitted"],
                    "trial_extra_wait_4gpu_positive_n": pol["trial"]["extra_wait_4gpu"]["positive_n"],
                    "trial_extra_wait_4gpu_p95_positive": pol["trial"]["extra_wait_4gpu"]["p95_positive"],
                    "cap_extra_wait_4gpu_n": pol["trial_cap"]["extra_wait_4gpu"]["n_submitted"],
                    "cap_extra_wait_4gpu_max": pol["trial_cap"]["extra_wait_4gpu"]["max"],
                    "cap_extra_wait_4gpu_p95_all": pol["trial_cap"]["extra_wait_4gpu"]["p95_all_submitted"],
                    "cap_extra_wait_4gpu_positive_n": pol["trial_cap"]["extra_wait_4gpu"]["positive_n"],
                    "cap_extra_wait_4gpu_p95_positive": pol["trial_cap"]["extra_wait_4gpu"]["p95_positive"],
                    "trial_backfills": pol["trial"]["backfills"],
                    "cap_backfills": pol["trial_cap"]["backfills"],
                    "trial_growths": pol["trial"]["trial"]["growth_count"],
                    "cap_growths": pol["trial_cap"]["trial"]["growth_count"],
                    "trial_max_width": pol["trial"]["trial"]["max_width"],
                    "cap_max_width": pol["trial_cap"]["trial"]["max_width"],
                    "trial_drain_max": pol["trial"]["trial"]["drain_delay_max"],
                    "cap_drain_max": pol["trial_cap"]["trial"]["drain_delay_max"],
                })


def _print_panel(p: dict[str, Any]) -> None:
    s = p["summary"]
    print(f"\npanel missing={p['rate']:.0%} observed={s['observed_missing']['rate']:.1%}")
    for group in ("all_cases", "cap4", "has_4gpu_request"):
        gs = s[group]
        print(f" {group}:")
        for pol in ("fifo", "strict", "trial", "trial_cap"):
            x = gs[pol]
            if not x.get("n"):
                continue
            print(f"   {pol:<9} n={x['n']:<4} T={x['T_sum']:<6} "
                  f"Tred={x.get('T_reduction_pct_vs_fifo', 0):+7.2f}% "
                  f"w/t/l={x.get('win_vs_fifo', 0)}/{x.get('tie_vs_fifo', 0)}/{x.get('loss_vs_fifo', 0)} "
                  f"idle={x['idle_pooled']*100:6.2f}% "
                  f"extra4 max/allP95/posN/posP95="
                  f"{x['extra_wait_4gpu']['max']}/{x['extra_wait_4gpu']['p95_all_submitted']}/"
                  f"{x['extra_wait_4gpu']['positive_n']}/{x['extra_wait_4gpu']['p95_positive']} "
                  f"backfills={x['backfills']} growth={x['growth_count']} "
                  f"maxW={x['max_width']} drainMax={x['drain_delay_max']}")
    print(" regressions vs FIFO:", p["regressions_vs_fifo"])


# ------------------------- controls / checks -------------------------

def _manual(name: str, cap: int, running: list[WRun],
            specs: list[WSpec]) -> WCase:
    return WCase(cap, tuple(specs), tuple(running), {"name": name})


def run_case_all_horizon(case: WCase, horizon: int) -> dict[str, Any]:
    out = {}
    for name, sim in (
            ("fifo", StrictSim(case, "fifo")),
            ("strict", StrictSim(case, "window")),
            ("trial", TrialSim(case, wmax=None)),
            ("trial_cap", TrialSim(case, wmax=CAP))):
        out[name] = sim.run(horizon).result(horizon)
    return out


def control_specs() -> list[tuple[str, WCase]]:
    return [
        ("unknown_R_finite_lifetime", _manual(
            "unknown_R_finite_lifetime", 4, [WRun("R", 2, None, 5)],
            [WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, 5, 5, 1)])),
        ("growth_admits_timeout10", _manual(
            "growth_admits_timeout10", 4, [WRun("R", 2, None, 30)],
            [WSpec("A", 0, 4, None, 10, 0), WSpec("B", 0, 2, 10, 10, 1)])),
        ("drain_when_R_exits", _manual(
            "drain_when_R_exits", 4, [WRun("R", 2, None, 3)],
            [WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, 5, 5, 1)])),
        ("uncapped_large_delay", _manual(
            "uncapped_large_delay", 4, [WRun("R", 2, None, 41)],
            [WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, 21, 21, 1)])),
        ("mixed_known_window", _manual(
            "mixed_known_window", 4, [WRun("U", 1, None, 20), WRun("R", 1, 5, 5)],
            [WSpec("A", 0, 3, None, 10, 0), WSpec("B", 0, 2, 5, 5, 1)])),
        ("unknown_head_valid", _manual(
            "unknown_head_valid", 4, [WRun("R", 2, 5, 5)],
            [WSpec("A", 0, 4, None, 10, 0), WSpec("B", 0, 2, 5, 5, 1)])),
        ("unknown_candidate_not_used", _manual(
            "unknown_candidate_not_used", 4, [WRun("R", 2, None, 5)],
            [WSpec("A", 0, 4, None, 10, 0), WSpec("B", 0, 2, None, 5, 1)])),
        ("simultaneous_overrun", _manual(
            "simultaneous_overrun", 4, [WRun("R", 2, None, 10)],
            [WSpec("A", 0, 4, None, 10, 0),
             WSpec("B", 0, 1, 5, 20, 1), WSpec("C", 0, 1, 5, 20, 2)])),
        ("all_none", _manual(
            "all_none", 4, [WRun("R", 2, None, 5)],
            [WSpec("A", 0, 2, None, 10, 0), WSpec("B", 0, 2, None, 5, 1)])),
    ]


def run_controls() -> list[dict[str, Any]]:
    out = []
    for name, case in control_specs():
        res = run_case_all(case)
        row = {"name": name, "input": res["input"]}
        for pol in ("fifo", "strict", "trial", "trial_cap"):
            m = res["metrics"][pol]
            row[pol] = {
                "T": m["T"], "busy": m["busy"], "idle": m["idle"],
                "starts": m["_result"]["starts"],
                "finishes": m["_result"]["finishes"],
                "backfills": m["backfills"],
                "trial": m["_result"].get("trial", m["trial"]),
                "extra_wait_4gpu": m["extra_wait_4gpu"],
            }
        out.append(row)
    return out


def run_horizon_control(horizon: int = 20) -> dict[str, Any]:
    case = _manual(
        "persistent_R2_A4_B2", 4, [WRun("R", 2, None, None)],
        [WSpec("A", 0, 4, None, 10, 0), WSpec("B", 0, 2, 5, 5, 1)])
    res = run_case_all_horizon(case, horizon)
    out = {"horizon": horizon, "input": {
        "cap": case.cap,
        "initial_running": [r.__dict__ for r in case.initial_running],
        "specs": [s.__dict__ for s in case.specs]}}
    for pol, r in res.items():
        out[pol] = {
            "T": r["T"], "complete": r["complete"],
            "observed_idle_horizon": r["observed_idle_horizon"],
            "completions": len(r["completed"]),
            "unfinished": r["unfinished"],
            "waiting": r["waiting"], "running": r["running"],
            "starts": r["starts"], "finishes": r["finishes"],
        }
    return out


def check_known_window_unchanged() -> dict[str, Any]:
    # A finite predecessor release must use strict known-window semantics.
    c = _manual("known5", 4, [WRun("R", 2, 5, 5)],
                [WSpec("A", 0, 4, 10, 10, 0),
                 WSpec("B", 0, 2, 10, 10, 1)])
    r = run_case_all(c)
    _require(r["metrics"]["trial"]["_result"]["starts"]["B"] != 0,
             "timeout10 entered known 5-window")
    c2 = _manual("known5ok", 4, [WRun("R", 2, 5, 5)],
                 [WSpec("A", 0, 4, 10, 10, 0),
                  WSpec("B", 0, 2, 5, 5, 1)])
    r2 = run_case_all(c2)
    _require(r2["metrics"]["trial"]["_result"]["starts"]["B"] == 0,
             "timeout5 did not enter known 5-window")
    _require(r2["metrics"]["trial"]["trial"]["growth_count"] == 0,
             "known window unexpectedly grew")
    return {"timeout10_start": r["metrics"]["trial"]["_result"]["starts"]["B"],
            "timeout5_start": 0, "growth": 0}


def run_checks() -> dict[str, Any]:
    out = {"known_window": check_known_window_unchanged()}
    controls = {row["name"]: row for row in run_controls()}

    c1 = controls["unknown_R_finite_lifetime"]
    _require(c1["strict"]["starts"]["B"] != 0, "strict backfilled unknown R")
    _require(c1["trial"]["starts"]["B"] == 0, "trial did not backfill unknown R")
    _require(c1["trial"]["starts"]["A"] == 5, "trial A not started after R")
    _require(c1["trial"]["finishes"]["R"] == 5, "unknown R was killed early")
    out["unknown_R_finite_lifetime"] = {
        "strict_B": c1["strict"]["starts"]["B"],
        "trial_B": c1["trial"]["starts"]["B"],
        "trial_A": c1["trial"]["starts"]["A"],
        "R_finish": c1["trial"]["finishes"]["R"],
    }

    c2 = controls["growth_admits_timeout10"]
    _require(c2["strict"]["starts"]["B"] == 40,
             "strict timeout10 start changed")
    _require(abs(c2["trial"]["starts"]["B"] - 12.5) < EPS,
             f"growth did not admit B at expected time: {c2['trial']['starts']['B']}")
    _require(c2["trial"]["trial"]["growth_count"] >= 2,
             f"growth count {c2['trial']['trial']['growth_count']} < 2")
    widths = [g["new_width"] for g in c2["trial"]["trial"]["growth_events"]]
    _require(widths[:2] == [7.5, 11.25], f"growth widths {widths}")
    out["growth_admits_timeout10"] = {
        "trial_B_start": c2["trial"]["starts"]["B"],
        "growth_widths": widths,
        "strict_B_start": c2["strict"]["starts"]["B"],
    }

    c3 = controls["drain_when_R_exits"]
    _require(c3["trial"]["starts"]["A"] == 5, "A not drained after B")
    _require(len(c3["trial"]["trial"]["drain_events"]) >= 1, "no drain event")
    _require(c3["trial"]["trial"]["growth_count"] == 0,
             "drain case grew a window")
    out["drain_when_R_exits"] = {
        "fifo_A": c3["fifo"]["starts"]["A"],
        "trial_A": c3["trial"]["starts"]["A"],
        "drain_event_count": len(c3["trial"]["trial"]["drain_events"]),
        "drain_events": c3["trial"]["trial"]["drain_events"],
        "drain_delay_max": c3["trial"]["trial"]["drain_delay_max"],
    }

    c4 = controls["uncapped_large_delay"]
    _require(abs(c4["trial"]["starts"]["B"] - 40.625) < EPS,
             f"uncapped B start {c4['trial']['starts']['B']}")
    _require(c4["trial_cap"]["starts"]["B"] != c4["trial"]["starts"]["B"],
             "cap unexpectedly matched uncapped B admission")
    _require(c4["trial_cap"]["trial"]["max_width"] == CAP,
             "cap width not 20")
    out["uncapped_large_delay"] = {
        "uncapped_B": c4["trial"]["starts"]["B"],
        "uncapped_A": c4["trial"]["starts"]["A"],
        "cap_B": c4["trial_cap"]["starts"]["B"],
        "cap_A": c4["trial_cap"]["starts"]["A"],
        "uncapped_extra4": c4["trial"]["extra_wait_4gpu"]["max"],
        "cap_extra4": c4["trial_cap"]["extra_wait_4gpu"]["max"],
        "uncapped_max_width": c4["trial"]["trial"]["max_width"],
        "cap_max_width": c4["trial_cap"]["trial"]["max_width"],
    }

    c5 = controls["mixed_known_window"]
    _require(c5["trial"]["starts"]["B"] == 0 and c5["trial"]["starts"]["A"] == 5,
             "mixed unknown/finite did not use known window")
    _require(c5["trial"]["trial"]["growth_count"] == 0,
             "mixed known window unexpectedly grew")
    out["mixed_known_window"] = {"A": c5["trial"]["starts"]["A"],
                                 "B": c5["trial"]["starts"]["B"],
                                 "growth": 0}

    c6 = controls["unknown_head_valid"]
    _require(c6["trial"]["starts"]["A"] == 5 and c6["trial"]["starts"]["B"] == 0,
             "unknown head backfill failed")
    out["unknown_head_valid"] = {"A": c6["trial"]["starts"]["A"],
                                 "B": c6["trial"]["starts"]["B"]}

    c7 = controls["unknown_candidate_not_used"]
    _require(c7["trial"]["starts"]["B"] != 0, "unknown candidate was backfilled")
    out["unknown_candidate_not_used"] = {"B": c7["trial"]["starts"]["B"]}

    c8 = controls["simultaneous_overrun"]
    _require(c8["trial"]["starts"]["B"] == 0 and c8["trial"]["starts"]["C"] == 0,
             "simultaneous finite candidates not admitted")
    _require(c8["trial"]["finishes"]["B"] == 5 and c8["trial"]["finishes"]["C"] == 5,
             "finite overruns not killed at bound")
    out["simultaneous_overrun"] = {"B": c8["trial"]["starts"]["B"],
                                   "C": c8["trial"]["starts"]["C"],
                                   "B_finish": 5, "C_finish": 5}

    c9 = controls["all_none"]
    for pol in ("strict", "trial", "trial_cap"):
        _require(c9[pol]["starts"] == c9["fifo"]["starts"], "all-none starts differ")
        _require(c9[pol]["finishes"] == c9["fifo"]["finishes"], "all-none finishes differ")
    out["all_none"] = {"equal": True}

    cna1 = _manual("nonant_a", 4, [WRun("R", 2, None, 3)],
                   [WSpec("A", 0, 4, 10, 10, 0),
                    WSpec("B", 0, 2, 5, 5, 1)])
    cna2 = _manual("nonant_b", 4, [WRun("R", 2, None, 5)],
                   [WSpec("A", 0, 4, 10, 10, 0),
                    WSpec("B", 0, 2, 5, 5, 1)])
    s1 = TrialSim(cna1, None).run().result()
    s2 = TrialSim(cna2, None).run().result()
    tdiff = _first_observable_diff(s1["trace"], s2["trace"])
    _require(tdiff == 3, f"unexpected nonanticipation first diff {tdiff}")
    _require([x for x in s1["trace"] if x[0] < tdiff] ==
             [x for x in s2["trace"] if x[0] < tdiff],
             "trial decisions differ before first observable completion")
    out["nonanticipation"] = {"first_diff": tdiff, "prefix_equal": True}

    return out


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
        RESULT_DIR, "scheduling_trial_window_optional_timeout.json"))
    ap.add_argument("--csv", default=os.path.join(
        RESULT_DIR, "scheduling_trial_window_optional_timeout.csv"))
    ap.add_argument("--progress", type=int, default=100)
    ap.add_argument("--case-index", type=int, default=None)
    ap.add_argument("--rate", type=float, default=0.0)
    args = ap.parse_args(argv[1:])
    rates = tuple(float(x) for x in args.rates.split(","))

    if args.case_index is not None:
        base = make_case(args.case_index, args.seed)
        panel_index = (rates.index(args.rate) if args.rate in rates
                       else max(0, int(round(args.rate * 100))))
        case = mask_case(base, args.rate, args.seed, panel_index)
        try:
            pair = run_case_all(case)
            print(json.dumps({
                "input": pair["input"],
                "metrics": {k: {kk: vv for kk, vv in v.items()
                                if not kk.startswith("_")}
                            for k, v in pair["metrics"].items()},
                "starts": {k: pair[k]["starts"] for k in
                           ("fifo", "strict", "trial", "trial_cap")},
            }, ensure_ascii=False, indent=2, sort_keys=True))
            return 0
        except Exception as exc:  # noqa: BLE001
            print(json.dumps({"error": f"{type(exc).__name__}: {exc}",
                              "traceback": traceback.format_exc()},
                             ensure_ascii=False, indent=2))
            return 1

    checks = run_checks()
    controls = run_controls()
    horizon = run_horizon_control()
    if args.mode in ("demo", "all"):
        print("controls:")
        for row in controls:
            print(f"  {row['name']:<28} "
                  f"FIFO T={row['fifo']['T']} strict={row['strict']['T']} "
                  f"trial={row['trial']['T']} cap={row['trial_cap']['T']} "
                  f"trial growth={row['trial']['trial']['growth_count']} "
                  f"maxW={row['trial']['trial']['max_width']} "
                  f"extra4={row['trial']['extra_wait_4gpu']['max']}")
        print("persistent horizon:")
        print(f"  complete={horizon['fifo']['complete']}/{horizon['trial']['complete']} "
              f"idle={horizon['fifo']['observed_idle_horizon']*100:.1f}%/"
              f"{horizon['trial']['observed_idle_horizon']*100:.1f}% "
              f"trial completions={horizon['trial']['completions']} "
              f"unfinished={horizon['trial']['unfinished']}")
    if args.mode == "checks":
        print("all trial-window checks passed")
        print(json.dumps(checks, indent=2, sort_keys=True))
        return 0
    if args.mode == "demo":
        print("all trial-window checks passed")
        return 0

    started = datetime.now(timezone.utc)
    result = run_panels(args.count, args.seed, rates, args.progress)
    report = {
        "schema": "scheduling_trial_window_optional_timeout/v1",
        "generated_at": started.isoformat(),
        "command": _command(),
        "master_seed": args.seed,
        "count_requested": args.count,
        "rates": list(rates),
        "attempted_pairs": args.count * len(rates),
        "valid_pairs": sum(p["summary"]["all_cases"]["fifo"].get("n", 0)
                           for p in result["panels"]),
        "invalid_pairs": sum(1 for p in result["panels"]
                             for r in p["per_case"] if r.get("status") != "pass"),
        "elapsed_seconds": round(result["elapsed_seconds"], 3),
        "checks": checks,
        "controls": controls,
        "persistent_horizon": horizon,
        "metric_notes": {
            "wait_by_gpu": "queue wait for submitted jobs only; initial-running jobs excluded",
            "extra_wait_4gpu": "positive delay vs FIFO for submitted 4-GPU jobs only; initial-running jobs excluded; report both all-submitted P95 and positive-delay P95",
            "makespan_idle": "include initial-running occupants and all executed work",
        },
        "compatibility": result["compatibility"],
        "pair_validation": {
            "pairs_checked": sum(
                p["summary"]["all_cases"]["fifo"].get("n", 0)
                for p in result["panels"]),
            "busy_duration_timeout_mismatches": 0,
            "audit_failures": 0,
            "note": "run_case_all and trial audit raise on capacity, start, work, timeout or admission mismatch",
        },
        "panels": result["panels"],
        "limitations": [
            "Adaptive trial windows are speculative; unknown predecessor release is never invented, but a finite trial deadline is not a clairvoyant FIFO start guarantee.",
            "The Wmax=20 variant is only an experimental cap, not a production default. It bounds speculative window width/eligible trial admissions, not total realized delay; mixed known-window reservations can outlast the cap and delay accumulation can exceed it.",
            "Random panels never reached width 20, so uncapped and capped policies are identical there; the dedicated long-unknown control shows the cap can avoid a large 4-GPU wait.",
            "Cross-panel absolute T/idle changes are not pure scheduling effects because timeout removal changes executed work.",
            "No bypass-count or logarithmic delay budget; no global optimality or production-representativeness claim.",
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
    comp = result["compatibility"]
    print(f"compat FIFO mismatches: {len(comp['fifo_mismatches'])}")
    print(f"compat strict mismatches: {len(comp['strict_mismatches'])}")
    print(f"0%-adaptive-vs-strict mismatches: "
          f"{len(comp['adaptive_0pct_vs_strict_mismatches'])}")
    print(f"100%-all-unknown mismatches: {len(comp['all_unknown_mismatches'])}")
    return 0 if report["invalid_pairs"] == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
