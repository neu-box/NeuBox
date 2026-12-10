#!/usr/bin/env python3
"""Online mixed-timeout resource-denial-budget scheduler, experimental only.

NEW policy name: mixed_budget_online.  It is NOT the old fixed-anchor exhaustive
optimizer and does not use a global Cmax objective, lambda, or factorial search.

Semantics:
  * permanent FIFO rank; fitting FIFO heads start normally, including None timeout;
  * a later finite-timeout candidate may backfill only if it fits free cards and,
    for every older waiting h, B_h - debt_h >= max(candidate timeout, remaining
    hard bounds of running overtakers of h);
  * debt_h grows only during intervals where h is waiting and
    free_without_later(h) >= g_h while actual free < g_h, capped at B_h;
  * B(g) = min(Dmax, B1 * (1 + beta*log2(g))), fixed at submission;
  * if the oldest waiting head would fit ignoring later-running jobs but is
    actually blocked by them, stop new backfills until it drains;
  * None timeout is never imputed/killed; only the engine uses hidden actual.

Usage:
  python3 -B experiments/scheduling_mixed_budget_online.py manifest
  python3 -B experiments/scheduling_mixed_budget_online.py all
  python3 -B experiments/scheduling_mixed_budget_online.py checks
  python3 -B experiments/scheduling_mixed_budget_online.py replay --case-index 0
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
import argparse
import csv
import hashlib
import json
import math
import os
import random
import statistics
import sys
import time
import traceback
from typing import Any, Optional

from scheduling_window import (
    WCase, WRun, WSpec, Sim as StrictSim, _p95, _first_observable_diff,
    sweep_capacity,
)
from scheduling_budget_compare import fifo_schedule
from scheduling_trial_window import TrialSim
from scheduling_budget import Sim as BudgetSim, Spec as BSpec, RunningSpec as BRunning, budget as budget_fn
from scheduling_blocking_mix import policy_metrics
from scheduling_cap20_benchmark import (
    BROAD_N, MASTER_SEED, make_broad_base, make_broad_case, run_policy,
    horizon_case_1, horizon_case_2, horizon_case_3,
)

RESULT_DIR = os.path.join(os.path.dirname(__file__), "results")
SAVED_BROAD = os.path.join(RESULT_DIR, "scheduling_cap20_benchmark.json")
PROTOCOL_PATH = os.path.join(RESULT_DIR, "scheduling_mixed_budget_online_protocol.json")
REPORT_PATH = os.path.join(RESULT_DIR, "scheduling_mixed_budget_online.json")
CSV_PATH = os.path.join(RESULT_DIR, "scheduling_mixed_budget_online.csv")
BOOTSTRAP_SEED = 20261212
BOOTSTRAP_N = 1000
B1_DEFAULT = 5.0
BETA_DEFAULT = 0.5
DMAX_DEFAULT = 10.0
B1_SENSITIVITY = (2.5, 5.0, 10.0, 20.0)
POLICIES = ("fifo", "strict", "trial", "cap20", "mixed_budget_online")


class OnlineBudgetError(RuntimeError):
    pass


def _require(ok: bool, msg: str) -> None:
    if not ok:
        raise OnlineBudgetError(msg)


def budget_value(g: int, B1: float = B1_DEFAULT,
                 beta: float = BETA_DEFAULT, Dmax: float = DMAX_DEFAULT) -> float:
    return min(Dmax, B1 * (1.0 + beta * math.log2(g)))


class MixedBudgetSim(StrictSim):
    def __init__(self, case: WCase, B1: float = B1_DEFAULT,
                 beta: float = BETA_DEFAULT, Dmax: float = DMAX_DEFAULT):
        super().__init__(case, "window")
        self.policy = "mixed_budget_online"
        self.B1, self.beta, self.Dmax = B1, beta, Dmax
        self.B = {j.id: budget_value(j.gpu, B1, beta, Dmax)
                  for j in self.jobs.values() if not j.initial}
        self.debt = {jid: 0.0 for jid in self.B}
        self.raw_debt = {jid: 0.0 for jid in self.B}
        self.debt_events: list[dict[str, Any]] = []
        self.admission_checks: list[dict[str, Any]] = []
        self.draining_head: Optional[str] = None

    def _accrue_debt(self, a: int, b: int) -> None:
        if b <= a:
            return
        dt = b - a
        for h in self.waiting:
            pred = sum(r.gpu for r in self.running
                       if r.initial or r.key < h.key)
            free_without = self.cap - pred
            if free_without >= h.gpu and self.free < h.gpu:
                self.debt[h.id] += dt
                self.raw_debt[h.id] += dt
                self.debt_events.append({
                    "a": a, "b": b, "h": h.id, "dt": dt,
                    "raw_after": self.raw_debt[h.id],
                    "debt_after": self.debt[h.id],
                    "over_budget": self.debt[h.id] > self.B[h.id] + 1e-9,
                })

    def _guard(self, cand: Any, now: float) -> tuple[bool, list[dict[str, Any]]]:
        if cand.timeout is None:
            return False, []
        older = [h for h in self.waiting if h.key < cand.key]
        checks = []
        for h in older:
            remaining = self.B[h.id] - self.debt[h.id]
            bounds = []
            unsupported = False
            for r in self.running:
                if r.key > h.key:
                    if r.timeout is None:
                        unsupported = True
                        bounds.append(math.inf)
                    else:
                        bounds.append(max(0.0, r.start + r.timeout - now))
            max_bound = max([cand.timeout] + bounds)
            ok = (not unsupported and remaining >= -1e-9 and
                  max_bound <= remaining + 1e-9)
            checks.append({
                "h": h.id, "remaining": remaining,
                "candidate_bound": cand.timeout,
                "max_running_overtaker_bound": max(
                    [x for x in bounds if x != math.inf], default=0.0),
                "max_bound": max_bound, "unsupported": unsupported, "ok": ok,
            })
            if not ok:
                return False, checks
        return True, checks

    def _dispatch_mixed(self, now: int) -> None:
        while self.waiting and self.waiting[0].gpu <= self.free:
            self._start(self.waiting.pop(0), now)
        if not self.waiting:
            self.draining_head = None
            return
        head = self.waiting[0]
        if self.draining_head is not None and self.draining_head != head.id:
            self.draining_head = None
        free_without = self.cap - sum(
            r.gpu for r in self.running if r.initial or r.key < head.key)
        if free_without >= head.gpu and self.free < head.gpu:
            if self.draining_head != head.id:
                self.trace.append((now, "drain_start", head.id))
            self.draining_head = head.id
            return
        if self.draining_head == head.id:
            return
        for cand in list(self.waiting[1:]):
            if cand.state != "waiting" or cand.timeout is None:
                continue
            if cand.gpu > self.free:
                continue
            ok, checks = self._guard(cand, now)
            if not ok:
                continue
            queue_ids = [j.id for j in self.waiting]
            idx = queue_ids.index(cand.id)
            free_before = self.free
            self.waiting.remove(cand)
            self._start(cand, now, kind="debt_backfill")
            self.admission_checks.append({
                "now": now, "candidate": cand.id,
                "free_before": free_before, "free_after": self.free,
                "candidate_bound": cand.timeout,
                "draining": self.draining_head is not None,
                "older_checks": checks,
                "queue_ids": queue_ids, "candidate_index": idx,
            })

    def run(self, horizon: Optional[int] = None) -> "MixedBudgetSim":
        _require(horizon is None or horizon > 0, "horizon must be positive")
        self.now = 0
        while True:
            self._complete_due(self.now)
            self._admit_due(self.now)
            self._dispatch_mixed(self.now)
            if all(j.state == "done" for j in self.jobs.values()):
                break
            nxt = self._next_event()
            if horizon is not None:
                if nxt is None or nxt >= horizon:
                    self._accrue_debt(self.now, horizon)
                    break
            elif nxt is None:
                raise OnlineBudgetError(
                    f"incomplete without horizon at t={self.now}")
            self._accrue_debt(self.now, nxt)
            self.now = nxt
        audit_mixed(self, horizon)
        return self

    def result(self, horizon: Optional[int] = None) -> dict[str, Any]:
        out = super().result(horizon)
        out["mixed_budget"] = {
            "B1": self.B1, "beta": self.beta, "Dmax": self.Dmax,
            "B": dict(self.B), "debt": dict(self.debt),
            "raw_debt": dict(self.debt),
            "remaining": {jid: max(0.0, self.B[jid] - self.debt[jid])
                          for jid in self.B},
            "saturated": sorted(jid for jid in self.B
                                if self.debt[jid] >= self.B[jid] - 1e-9),
            "max_debt_ratio": max((self.debt[jid] / self.B[jid]
                                   for jid in self.B), default=0.0),
            "debt_events": len(self.debt_events),
            "admission_checks": list(self.admission_checks),
            "debt_ledger": list(self.debt_events),
        }
        return out


def audit_mixed(sim: MixedBudgetSim, horizon: Optional[int] = None) -> None:
    complete = all(j.finish is not None for j in sim.jobs.values())
    _require(len(sim.started_ids) == len(set(sim.started_ids)),
             "duplicate start")
    intervals = []
    for j in sim.jobs.values():
        if j.start is None:
            continue
        _require(j.start >= j.arrival, f"pre-arrival start {j.id}")
        if j.finish is not None:
            expected = (j.start + min(j.actual, j.timeout)
                        if j.timeout is not None else j.start + j.actual)
            _require(j.finish == expected, f"duration mismatch {j.id}")
            end = j.finish
        else:
            _require(horizon is not None, f"unfinished without horizon {j.id}")
            end = horizon
        intervals.append((j.start, end, j.gpu, j.id))
        if not j.initial:
            _require(j.id in sim.B, f"missing B {j.id}")
            _require(sim.debt[j.id] <= sim.B[j.id] + 1e-9,
                     f"debt exceeds B {j.id}")
            _require(abs(sim.B[j.id] - budget_value(
                j.gpu, sim.B1, sim.beta, sim.Dmax)) < 1e-9,
                f"B changed {j.id}")
    sweep_capacity(intervals, sim.cap)
    if horizon is None:
        _require(complete, "non-horizon incomplete")
    _require(all(sim.trace[i][0] <= sim.trace[i + 1][0]
                 for i in range(len(sim.trace) - 1)),
             "trace time backwards")
    raw_sum = {jid: 0.0 for jid in sim.B}
    for e in sim.debt_events:
        raw_sum[e["h"]] += e["dt"]
    for jid in sim.B:
        _require(abs(sim.raw_debt[jid] - raw_sum[jid]) < 1e-9,
                 f"raw debt ledger mismatch {jid}")
        _require(abs(sim.debt[jid] - raw_sum[jid]) < 1e-9,
                 f"debt integration mismatch {jid}")
        _require(sim.debt[jid] <= sim.B[jid] + 1e-9,
                 f"UNCAPPED DEBT EXCEEDS B {jid}: {sim.debt[jid]} > {sim.B[jid]}")
    for a in sim.admission_checks:
        cand = sim.jobs[a["candidate"]]
        _require(not a.get("draining", False), "admission while draining")
        _require(cand.timeout is not None, "unknown candidate admitted")
        _require(cand.start == a["now"], "candidate did not start now")
        _require(cand.gpu <= a["free_before"], "candidate exceeds free")
        _require(cand.gpu == a["free_before"] - a["free_after"],
                 "free accounting")
        _require(a["older_checks"] ==
                 [c for c in a["older_checks"] if c["ok"]],
                 "failed older guard admitted")
        for c in a["older_checks"]:
            _require(c["remaining"] >= -1e-9, f"negative remaining {c}")
            _require(c["max_bound"] <= c["remaining"] + 1e-9,
                     f"max-bound guard violated {c}")


def _duration_map(res: dict[str, Any]) -> dict[str, Optional[float]]:
    return {r["id"]: (None if r["start"] is None or r["finish"] is None
                      else r["finish"] - r["start"])
            for r in res["records"]}


def _timeout_map(res: dict[str, Any]) -> dict[str, bool]:
    return {r["id"]: bool(r.get(
        "timed_out",
        r.get("timeout") is not None and
        (r.get("actual") is None or r.get("actual") > r.get("timeout"))))
        for r in res["records"]}


def _debt_summary(case: WCase, fifo: dict[str, Any],
                  new: dict[str, Any]) -> dict[str, Any]:
    fifo_starts = {r["id"]: r["start"] for r in fifo["records"]}
    mb = new["mixed_budget"]
    ratios = []
    added_vals = []
    debt_vals = []
    conservative = 0
    cascade = 0
    both = 0
    for j in case.specs:
        d = mb["debt"].get(j.id, 0.0)
        start = new["starts"].get(j.id)
        fs = fifo_starts.get(j.id)
        if start is None or fs is None:
            continue
        added = max(0, start - fs)
        debt_vals.append(d)
        added_vals.append(added)
        ratios.append(d / mb["B"][j.id] if mb["B"][j.id] else 0.0)
        if d > 0 and added == 0:
            conservative += 1
        elif d == 0 and added > 0:
            cascade += 1
        elif d > 0 and added > 0:
            both += 1
    return {
        "n_submitted": len(case.specs),
        "debt_positive": sum(1 for d in debt_vals if d > 0),
        "saturated": len(mb["saturated"]),
        "max_debt": max(debt_vals) if debt_vals else 0.0,
        "max_ratio": max(ratios) if ratios else 0.0,
        "mean_ratio": statistics.fmean(ratios) if ratios else 0.0,
        "conservative_debt_no_added_wait": conservative,
        "added_wait_no_debt": cascade,
        "both_debt_and_added_wait": both,
        "max_actual_added_wait": max(added_vals) if added_vals else 0.0,
        "max_debt_vs_added_gap": max((d - a for d, a in
                                      zip(debt_vals, added_vals)), default=0.0),
    }


def load_saved_broad() -> tuple[list[dict[str, Any]], str]:
    _require(os.path.exists(SAVED_BROAD), "saved broad report missing")
    r = json.load(open(SAVED_BROAD))
    _require(r["broad"]["valid"] == 5000 and r["broad"]["invalid"] == 0,
             "saved broad report is not 5000 valid")
    rows = r["broad"]["per_case"]
    _require(len(rows) == 5000, "saved broad per_case count")
    blob = json.dumps([{ "id": x["id"], "config": x["config"]}
                       for x in rows], sort_keys=True).encode()
    return rows, hashlib.sha256(blob).hexdigest()


def make_case_from_saved(row: dict[str, Any]) -> WCase:
    c = row["config"]
    case = make_broad_case(make_broad_base(c["stratum_idx"], c["base_seed"]),
                           c["missing_rate"])
    _require(case.meta["case_id"] == row["id"], "case id mismatch")
    for k in ("stratum", "k_actual", "missing_rate", "n1", "n2"):
        _require(case.meta[k] == c[k], f"case config mismatch {k}")
    return case


def protocol_dict(fingerprint: str) -> dict[str, Any]:
    return {
        "schema": "scheduling_mixed_budget_online_protocol/v1",
        "frozen_at": datetime.now(timezone.utc).isoformat(),
        "seed": {"broad_data": MASTER_SEED, "bootstrap": BOOTSTRAP_SEED},
        "dataset": {
            "source": SAVED_BROAD,
            "valid_workloads": 5000,
            "independent_base_clusters": 1000,
            "strata": 20, "base_seeds_per_stratum": 50,
            "missing_rates": [0.0, 0.25, 0.5, 0.75, 1.0],
            "gpus": 4, "submitted_jobs": BROAD_N,
            "fingerprint_sha256": fingerprint,
        },
        "new_policy": {
            "name": "mixed_budget_online",
            "B1": B1_DEFAULT, "beta": BETA_DEFAULT, "Dmax": DMAX_DEFAULT,
            "B(g)": "min(Dmax, B1*(1+beta*log2(g))) fixed at submission",
            "debt": "uncapped true integrated interval debt: free_without_later(h)>=g_h and actual_free<g_h; admission uses B_h-d_h; audit expects d_h<=B_h and exposes violations",
            "admission": "for every older waiting h: B_h-d_h >= max(candidate timeout, running overtaker remaining hard bounds)",
            "drain": "stop new backfills when oldest head would fit ignoring later-running jobs but is actually blocked by them",
            "unknown": "timeout None never imputed or killed; later None candidates cannot backfill",
            "search": "FIFO scan, no lambda/Cmax/factorial search",
        },
        "sensitivity": {
            "B1": list(B1_SENSITIVITY),
            "Dmax": {b: 2.0 * b for b in B1_SENSITIVITY},
            "beta": BETA_DEFAULT,
        },
        "comparisons": ["fifo", "strict", "trial_uncapped", "cap20", "mixed_budget_online"],
        "metrics": {
            "makespan": "sum/mean, win/tie/loss vs FIFO",
            "idle": "pooled=1-sum(busy)/sum(4*T) with own denominator; mean per-case separately",
            "fairness": "submitted4 wait and positive added wait vs FIFO; all and positive p95/p99/max; debt stats",
            "ci": "1000-resample paired cluster bootstrap by base case; pooled idle ratio; point=empirical",
        },
        "decision_note": "No user-approved fairness threshold; report effect sizes, tails, family exceptions and non-dominance.",
        "limitations": [
            "Synthetic workloads; no established real-world distribution.",
            "Experimental online heuristic, not the old fixed-anchor optimizer and not globally optimal.",
            "Debt is an uncapped conservative public-clock, not a theoretical end-to-end FIFO wait bound; any d_h>B_h is an invariant failure to expose, not silently clamp.",
            "Budget sensitivities are predeclared, not tuned defaults or user-approved delay tolerances.",
        ],
    }


def write_protocol() -> None:
    rows, fp = load_saved_broad()
    os.makedirs(RESULT_DIR, exist_ok=True)
    with open(PROTOCOL_PATH, "w", encoding="utf-8") as f:
        json.dump(protocol_dict(fp), f, ensure_ascii=False, sort_keys=True)
        f.write("\n")


def run_new(case: WCase, B1: float = B1_DEFAULT) -> tuple[dict[str, Any], float]:
    t0 = time.perf_counter()
    Dmax = 2.0 * B1
    res = MixedBudgetSim(case, B1, BETA_DEFAULT, Dmax).run().result()
    return res, (time.perf_counter() - t0) * 1000.0


def run_one_broad(case: WCase) -> dict[str, Any]:
    results = {}
    cpu = {}
    for p in ("fifo", "strict", "trial", "cap20"):
        results[p], cpu[p] = run_policy(case, p)
    new, cpu["mixed_budget_online"] = run_new(case, B1_DEFAULT)
    results["mixed_budget_online"] = new
    fifo = results["fifo"]
    for p, r in results.items():
        _require(r["complete"], f"{p} incomplete")
        _require(r["busy"] == fifo["busy"], f"{p} busy mismatch")
        _require(_duration_map(r) == _duration_map(fifo), f"{p} duration mismatch")
        _require(_timeout_map(r) == _timeout_map(fifo), f"{p} timeout mismatch")
    metrics = {p: policy_metrics(r, fifo) for p, r in results.items()}
    return {
        "results": results, "metrics": metrics, "cpu_ms": cpu,
        "debt": _debt_summary(case, fifo, new),
    }


def run_broad(rows_saved: list[dict[str, Any]], progress: int) -> dict[str, Any]:
    rows = []
    invalid = []
    parity = {"checked": 0, "mismatches": []}
    cpu = {p: 0.0 for p in POLICIES}
    sens_rows = []
    sens_cpu = {b: 0.0 for b in B1_SENSITIVITY}
    t0 = time.perf_counter()
    for i, saved in enumerate(rows_saved):
        case = make_case_from_saved(saved)
        try:
            pair = run_one_broad(case)
            for p in POLICIES:
                cpu[p] += pair["cpu_ms"][p]
            for p in ("fifo", "strict", "trial", "cap20"):
                sr = saved["policies"][p]
                gr = pair["results"][p]
                if (abs(sr["T"] - gr["T"]) > 1e-9 or
                        abs(sr["busy"] - gr["busy"]) > 1e-9 or
                        abs(sr["idle"] - gr["idle"]) > 1e-12):
                    parity["mismatches"].append({"id": saved["id"], "policy": p})
            parity["checked"] += 1
            metrics = {}
            waits = {}
            extra4 = {}
            for p, m in pair["metrics"].items():
                metrics[p] = {k: v for k, v in m.items() if not k.startswith("_")}
                waits[p] = m["_waits"]
                extra4[p] = m["_extra4"]
            rows.append({
                "status": "pass", "id": saved["id"], "config": saved["config"],
                "policies": metrics,
                "_waits": waits, "_extra4": extra4,
                "debt": pair["debt"],
            })
            for b1 in B1_SENSITIVITY:
                if b1 == B1_DEFAULT:
                    r = pair["results"]["mixed_budget_online"]
                else:
                    r, cms = run_new(case, b1)
                    sens_cpu[b1] += cms
                _require(r["busy"] == pair["results"]["fifo"]["busy"],
                         "sensitivity busy mismatch")
                sens_rows.append({"id": saved["id"], "B1": b1,
                                  "T": r["T"], "busy": r["busy"],
                                  "idle": r["idle"], "fifo_T": pair["results"]["fifo"]["T"],
                                  "fifo_busy": pair["results"]["fifo"]["busy"],
                                  "fifo_idle": pair["results"]["fifo"]["idle"],
                                  "config": saved["config"]})
        except Exception as exc:  # noqa: BLE001
            invalid.append({"status": "invalid", "id": saved["id"],
                            "config": saved["config"],
                            "error": f"{type(exc).__name__}: {exc}",
                            "traceback": traceback.format_exc()})
        if progress and ((i + 1) % progress == 0 or i + 1 == len(rows_saved)):
            print(f"broad {i+1}/{len(rows_saved)} "
                  f"elapsed={time.perf_counter()-t0:.1f}s", flush=True)
    return {"rows": rows, "invalid": invalid, "parity": parity, "cpu_ms": cpu,
            "sensitivity_rows": sens_rows, "sensitivity_cpu_ms": sens_cpu,
            "elapsed_seconds": time.perf_counter() - t0}


def _pct(values: list[float], q: float) -> Optional[float]:
    if not values:
        return None
    s = sorted(values)
    return s[max(0, math.ceil(q * len(s)) - 1)]


def _summarize(rows: list[dict[str, Any]], pols: tuple[str, ...]) -> dict[str, Any]:
    if not rows:
        return {"n": 0}
    fifo_T = [r["policies"]["fifo"]["T"] for r in rows]
    out = {"n": len(rows)}
    for pol in pols:
        T = [r["policies"][pol]["T"] for r in rows]
        idle = [r["policies"][pol]["idle"] for r in rows]
        capT = sum(4.0 * t for t in T)
        idleT = sum(4.0 * t - r["policies"][pol]["busy"] for t, r in zip(T, rows))
        extra = []
        waits = []
        for r in rows:
            extra.extend(r["_extra4"][pol])
            waits.extend(r["_waits"][pol][4])
        pos = [x for x in extra if x > 0]
        out[pol] = {
            "T_sum": sum(T), "T_mean": statistics.fmean(T),
            "T_change_pct_vs_fifo": ((statistics.fmean(fifo_T) - statistics.fmean(T)) /
                                     statistics.fmean(fifo_T) * 100.0),
            "win_vs_fifo": sum(t < f for t, f in zip(T, fifo_T)),
            "tie_vs_fifo": sum(t == f for t, f in zip(T, fifo_T)),
            "loss_vs_fifo": sum(t > f for t, f in zip(T, fifo_T)),
            "idle_mean": statistics.fmean(idle),
            "idle_pooled": idleT / capT,
            "extra4_affected": len(pos),
            "extra4_affected_fraction": len(pos) / len(extra) if extra else 0.0,
            "extra4_p95_all": _pct(extra, .95), "extra4_p99_all": _pct(extra, .99),
            "extra4_max": max(extra) if extra else 0.0,
            "extra4_p95_positive": _pct(pos, .95), "extra4_p99_positive": _pct(pos, .99),
            "extra4_max_positive": max(pos) if pos else None,
            "wait4_mean": statistics.fmean(waits) if waits else None,
            "wait4_p95": _p95(waits),
        }
    return out


def _group(rows: list[dict[str, Any]], key: str) -> dict[str, Any]:
    groups = {}
    for r in rows:
        groups.setdefault(str(r["config"][key]), []).append(r)
    return {k: _summarize(v, POLICIES) for k, v in sorted(groups.items())}


def _tail(values: list[float]) -> dict[str, Any]:
    if not values:
        return {"n": 0}
    s = sorted(values)
    pos = [x for x in s if x > 0]
    def pct(xs: list[float], q: float) -> Optional[float]:
        return xs[max(0, math.ceil(q * len(xs)) - 1)] if xs else None
    return {"n": len(s), "affected": len(pos),
            "affected_fraction": len(pos) / len(s),
            "mean": statistics.fmean(s),
            "p95_all": pct(s, .95), "p99_all": pct(s, .99), "max_all": s[-1],
            "p95_positive": pct(pos, .95), "p99_positive": pct(pos, .99),
            "max_positive": max(pos) if pos else None}


def _bootstrap(rows: list[dict[str, Any]], policy: str, ref: str,
               metric: str) -> dict[str, Any]:
    clusters = {}
    for r in rows:
        cid = f"{r['config']['stratum_idx']}_{r['config']['base_seed']}"
        clusters.setdefault(cid, []).append(r)
    cids = list(clusters)
    def stat(sample: list[dict[str, Any]], pol: str) -> float:
        if metric == "T":
            return statistics.fmean(x["policies"][pol]["T"] for x in sample)
        capT = sum(4.0 * x["policies"][pol]["T"] for x in sample)
        idle = sum(4.0 * x["policies"][pol]["T"] -
                   x["policies"][pol]["busy"] for x in sample)
        return idle / capT
    full = [x for c in cids for x in clusters[c]]
    scale = 100.0 if metric == "pooled_idle_pp" else 1.0
    point = (stat(full, policy) - stat(full, ref)) * scale
    rng = random.Random(BOOTSTRAP_SEED)
    vals = []
    for _ in range(BOOTSTRAP_N):
        sample = [x for _ in cids for x in clusters[rng.choice(cids)]]
        vals.append((stat(sample, policy) - stat(sample, ref)) * scale)
    vals.sort()
    return {"metric": metric, "policy": policy, "ref": ref,
            "point_estimate": point,
            "bootstrap_mean": statistics.fmean(vals),
            "ci95": [vals[int(.025 * len(vals))],
                     vals[min(len(vals)-1, int(.975 * len(vals)))]],
            "n_bootstrap": BOOTSTRAP_N,
            "unit": "base-case cluster (masked variants grouped)"}


def _sensitivity_summary(rows: list[dict[str, Any]]) -> dict[str, Any]:
    out = {}
    for b1 in B1_SENSITIVITY:
        sub = [r for r in rows if r["B1"] == b1]
        T = [r["T"] for r in sub]
        fT = [r["fifo_T"] for r in sub]
        capT = sum(4.0 * r["T"] for r in sub)
        idleT = sum(4.0 * r["T"] - r["busy"] for r in sub)
        out[str(b1)] = {
            "n": len(sub), "T_mean": statistics.fmean(T),
            "T_sum": sum(T),
            "T_change_pct_vs_fifo": ((statistics.fmean(fT) - statistics.fmean(T)) /
                                     statistics.fmean(fT) * 100.0),
            "win_vs_fifo": sum(t < f for t, f in zip(T, fT)),
            "tie_vs_fifo": sum(t == f for t, f in zip(T, fT)),
            "loss_vs_fifo": sum(t > f for t, f in zip(T, fT)),
            "idle_pooled": idleT / capT,
        }
    return out


def _debt_aggregate(rows: list[dict[str, Any]]) -> dict[str, Any]:
    vals = [r["debt"] for r in rows]
    return {
        "cases": len(vals),
        "debt_positive_jobs": sum(v["debt_positive"] for v in vals),
        "saturated_jobs": sum(v["saturated"] for v in vals),
        "max_debt": max((v["max_debt"] for v in vals), default=0.0),
        "max_ratio": max((v["max_ratio"] for v in vals), default=0.0),
        "mean_ratio": statistics.fmean(v["mean_ratio"] for v in vals) if vals else 0.0,
        "conservative_debt_no_added_wait": sum(
            v["conservative_debt_no_added_wait"] for v in vals),
        "added_wait_no_debt": sum(v["added_wait_no_debt"] for v in vals),
        "both_debt_and_added_wait": sum(v["both_debt_and_added_wait"] for v in vals),
        "max_actual_added_wait": max((v["max_actual_added_wait"] for v in vals),
                                     default=0.0),
        "max_debt_vs_added_gap": max((v["max_debt_vs_added_gap"] for v in vals),
                                     default=0.0),
    }


def _horizon_run(case: WCase, horizon: int) -> dict[str, Any]:
    row = {"name": case.meta["name"], "horizon": horizon,
           "input": {"cap": case.cap,
                     "initial_running": [r.__dict__ for r in case.initial_running],
                     "specs": [s.__dict__ for s in case.specs]}}
    for p in ("fifo", "strict", "trial", "cap20"):
        if p == "fifo":
            r = StrictSim(case, "fifo").run(horizon).result(horizon)
        elif p == "strict":
            r = StrictSim(case, "window").run(horizon).result(horizon)
        elif p == "trial":
            r = TrialSim(case, None).run(horizon).result(horizon)
        else:
            r = TrialSim(case, 20.0).run(horizon).result(horizon)
        row[p] = {"T": r["T"], "complete": r["complete"],
                  "observed_idle": r["observed_idle_horizon"],
                  "completions": len(r["completed"]),
                  "unfinished": r["unfinished"], "waiting": r["waiting"],
                  "running": r["running"], "starts": r["starts"]}
    new = MixedBudgetSim(case, B1_DEFAULT, BETA_DEFAULT, DMAX_DEFAULT).run(horizon).result(horizon)
    row["mixed_budget_online"] = {
        "T": new["T"], "complete": new["complete"],
        "observed_idle": new["observed_idle_horizon"],
        "completions": len(new["completed"]),
        "unfinished": new["unfinished"], "waiting": new["waiting"],
        "running": new["running"], "starts": new["starts"],
        "debt": new["mixed_budget"]["debt"],
        "saturated": new["mixed_budget"]["saturated"],
    }
    return row


def _manual(name: str, specs: list[WSpec], runs: list[WRun]) -> WCase:
    return WCase(4, tuple(specs), tuple(runs), {"name": name})


def _budget_old(case: WCase) -> dict[str, Any]:
    specs = tuple(BSpec(s.id, s.arrival, s.gpu, s.timeout, s.actual)
                  for s in case.specs)
    runs = tuple(BRunning(r.id, r.gpu, r.timeout if r.timeout is not None else 1,
                          r.actual if r.actual is not None else 1, r.start)
                 for r in case.initial_running)
    _require(all(s.timeout is not None for s in specs) and
             all(r.timeout is not None for r in case.initial_running),
             "old budget requires finite timeouts")
    sim = BudgetSim(4, specs, initial_running=runs,
                    D1=5.0, beta=0.5, Dmax=10.0, lam=0.5).run()
    return {"T": sim.makespan,
            "starts": {j.id: j.start for j in sim.jobs.values()}}


def run_controls() -> dict[str, Any]:
    out = {}
    def all_new(case: WCase) -> dict[str, Any]:
        res = {}
        for p in ("fifo", "strict", "trial", "cap20"):
            res[p] = run_policy(case, p)[0]
        res["mixed_budget_online"] = run_new(case)[0]
        return res
    # unknown R2, head A4, finite B5
    c = _manual("unknown_R5_A4_B5", [
        WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, 5, 5, 1)],
        [WRun("R", 2, None, 5, 0)])
    r = all_new(c)
    out["unknown_R5_A4_B5"] = {p: {"T": r[p]["T"], "starts": r[p]["starts"]}
                               for p in r}
    # no-timeout candidate cannot backfill
    c = _manual("none_candidate", [
        WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, None, 5, 1)],
        [WRun("R", 2, None, 5, 0)])
    r = all_new(c)
    out["none_candidate"] = {"new_starts": r["mixed_budget_online"]["starts"]}
    # known gap10 candidate12: new rejects, old optimizer admits
    c = _manual("gap10_candidate12", [
        WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, 12, 12, 1)],
        [WRun("R", 2, 10, 10, 0)])
    r = all_new(c)
    out["gap10_candidate12"] = {
        "fifo_T": r["fifo"]["T"], "strict_T": r["strict"]["T"],
        "old_budget_T": _budget_old(c)["T"],
        "new_T": r["mixed_budget_online"]["T"],
        "new_starts": r["mixed_budget_online"]["starts"]}
    c = _manual("gap10_candidate30", [
        WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, 30, 30, 1)],
        [WRun("R", 2, 10, 10, 0)])
    r = all_new(c)
    out["gap10_candidate30"] = {
        "old_budget_T": _budget_old(c)["T"],
        "new_T": r["mixed_budget_online"]["T"],
        "new_starts": r["mixed_budget_online"]["starts"]}
    # severe early release
    c = _manual("early_release_1000_1", [
        WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, 900, 900, 1)],
        [WRun("R", 2, 1000, 1, 0)])
    r = all_new(c)
    out["early_release_1000_1"] = {
        "fifo": {"T": r["fifo"]["T"], "A": r["fifo"]["starts"]["A"]},
        "strict": {"T": r["strict"]["T"], "A": r["strict"]["starts"]["A"]},
        "trial": {"T": r["trial"]["T"], "A": r["trial"]["starts"]["A"]},
        "cap20": {"T": r["cap20"]["T"], "A": r["cap20"]["starts"]["A"]},
        "old_budget": {"T": _budget_old(c)["T"],
                       "A": _budget_old(c)["starts"]["A"]},
        "new": {"T": r["mixed_budget_online"]["T"],
                "A": r["mixed_budget_online"]["starts"]["A"]},
    }
    # parallel candidates: max not sum
    c = _manual("parallel_candidates", [
        WSpec("A", 0, 4, 10, 10, 0),
        WSpec("B", 0, 1, 6, 6, 1), WSpec("C", 0, 1, 6, 6, 2)],
        [WRun("R", 2, None, 10, 0)])
    r = all_new(c)
    out["parallel_candidates"] = {
        "new_starts": r["mixed_budget_online"]["starts"],
        "B": r["mixed_budget_online"]["starts"]["B"],
        "C": r["mixed_budget_online"]["starts"]["C"]}
    # multiple older waiting h: candidate 8 rejected by younger older h budget5
    c = _manual("multiple_older", [
        WSpec("A", 0, 4, 10, 10, 0),
        WSpec("C", 0, 2, 20, 20, 1), WSpec("B", 0, 1, 8, 8, 2)],
        [WRun("R", 2, None, 10, 0)])
    r = all_new(c)
    out["multiple_older"] = {
        "new_starts": r["mixed_budget_online"]["starts"],
        "B_start": r["mixed_budget_online"]["starts"]["B"],
        "C_start": r["mixed_budget_online"]["starts"]["C"]}
    # drain/debt: R actual5, A head, B timeout10
    c = _manual("drain_debt", [
        WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, 10, 10, 1),
        WSpec("C", 6, 1, 1, 1, 2)],
        [WRun("R", 2, None, 5, 0)])
    r = all_new(c)
    mb = r["mixed_budget_online"]["mixed_budget"]
    out["drain_debt"] = {
        "new_starts": r["mixed_budget_online"]["starts"],
        "A_debt": mb["debt"].get("A"), "A_start": r["mixed_budget_online"]["starts"]["A"]}
    # equality budget: candidate timeout exactly equals remaining B_A=10
    c = _manual("equality_budget", [
        WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, 10, 10, 1)],
        [WRun("R", 2, None, 10, 0)])
    r = all_new(c)
    out["equality_budget"] = {"new_starts": r["mixed_budget_online"]["starts"]}
    # sequential short backfills while unknown R still blocks A
    c = _manual("sequential_short", [
        WSpec("A", 0, 4, 10, 10, 0),
        WSpec("B", 0, 1, 2, 2, 1), WSpec("C", 0, 1, 2, 2, 2),
        WSpec("D", 0, 1, 2, 2, 3)],
        [WRun("R", 2, None, 10, 0)])
    r = all_new(c)
    mb = r["mixed_budget_online"]["mixed_budget"]
    out["sequential_short"] = {
        "new_starts": r["mixed_budget_online"]["starts"],
        "A_debt": mb["debt"].get("A")}
    # conservative debt behind earlier waiting head A, later overtaker B
    c = _manual("conservative_debt", [
        WSpec("A", 0, 4, 10, 10, 0), WSpec("C", 0, 2, 20, 20, 1),
        WSpec("B", 0, 2, 7, 7, 2)],
        [WRun("R", 2, None, 5, 0)])
    r = all_new(c)
    mb = r["mixed_budget_online"]["mixed_budget"]
    ledger_c = sum(e["dt"] for e in mb["debt_ledger"] if e["h"] == "C")
    ledger_a = sum(e["dt"] for e in mb["debt_ledger"] if e["h"] == "A")
    out["conservative_debt"] = {
        "new_starts": r["mixed_budget_online"]["starts"],
        "A_debt": mb["debt"].get("A"), "C_debt": mb["debt"].get("C"),
        "A_debt_ledger_sum": ledger_a, "C_debt_ledger_sum": ledger_c,
        "C_B": mb["B"].get("C")}
    _require(abs(mb["debt"]["C"] - 5.0) < 1e-9,
             f"conservative C debt {mb['debt']['C']} != 5")
    _require(abs(ledger_c - 5.0) < 1e-9,
             f"conservative C ledger {ledger_c} != 5")
    _require(abs(mb["debt"]["A"] - 2.0) < 1e-9,
             f"conservative A debt {mb['debt']['A']} != 2")
    _require(r["mixed_budget_online"]["starts"]["B"] == 0,
             "conservative B did not start at 0")
    _require(r["mixed_budget_online"]["starts"]["A"] == 7,
             "conservative A did not start at 7")
    # all None equality
    c = _manual("all_none", [
        WSpec("A", 0, 2, None, 10, 0), WSpec("B", 0, 2, None, 5, 1)],
        [WRun("R", 2, None, 5, 0)])
    r = all_new(c)
    out["all_none"] = {p: r[p]["starts"] for p in r}
    # hard kill / simultaneous release+arrival
    c = _manual("hard_kill", [WSpec("A", 0, 2, 5, 10, 0)], [])
    r = all_new(c)
    out["hard_kill"] = {p: r[p]["finishes"]["A"] for p in r}
    c = _manual("simultaneous", [
        WSpec("A", 5, 2, 5, 5, 0), WSpec("B", 5, 2, 5, 5, 1)],
        [WRun("R", 2, 5, 5, 0)])
    r = all_new(c)
    out["simultaneous"] = {p: r[p]["starts"] for p in r}
    # nonanticipation
    c1 = _manual("na1", [WSpec("A", 0, 4, 10, 10, 0),
                         WSpec("B", 0, 2, 5, 5, 1)], [WRun("R", 2, 10, 3, 0)])
    c2 = _manual("na2", [WSpec("A", 0, 4, 10, 10, 0),
                         WSpec("B", 0, 2, 5, 5, 1)], [WRun("R", 2, 10, 5, 0)])
    s1 = MixedBudgetSim(c1).run().result()
    s2 = MixedBudgetSim(c2).run().result()
    td = _first_observable_diff(s1["trace"], s2["trace"])
    out["nonanticipation"] = {
        "first_diff": td,
        "prefix_equal": [x for x in s1["trace"] if x[0] < td] ==
                        [x for x in s2["trace"] if x[0] < td]}
    # determinism
    a = MixedBudgetSim(c1).run().result(); b = MixedBudgetSim(c1).run().result()
    out["determinism"] = {"same_starts": a["starts"] == b["starts"],
                          "same_debt": a["mixed_budget"]["debt"] == b["mixed_budget"]["debt"]}
    # scale invariance: scale all times and B1/Dmax by 10
    c10 = _manual("scale10", [
        WSpec("A", 0, 4, 100, 100, 0), WSpec("B", 0, 2, 50, 50, 1)],
        [WRun("R", 2, None, 50, 0)])
    n0 = MixedBudgetSim(c1, 5.0, .5, 10.0).run().result()
    n10 = MixedBudgetSim(c10, 50.0, .5, 100.0).run().result()
    expected = {k: (None if v is None else v * 10)
                for k, v in n0["starts"].items()}
    out["scale_invariance"] = {"equal": n10["starts"] == expected,
                               "starts": n10["starts"]}
    # FIFO oracle sample
    base = make_broad_base(0, 0)
    case = make_broad_case(base, 0.0)
    ref = fifo_schedule(case.cap, case.specs, case.initial_running)
    got = StrictSim(case, "fifo").run().result()
    out["fifo_oracle"] = {"T_equal": ref.T == got["T"],
                          "busy_equal": ref.busy == got["busy"],
                          "starts_equal": {r.id: r.start for r in ref.recs} == got["starts"]}
    return out


def _actual_fifo_regressions(rows: list[dict[str, Any]], n: int = 3) -> list[dict[str, Any]]:
    bad = [r for r in rows if r["policies"]["mixed_budget_online"]["T"] >
           r["policies"]["fifo"]["T"]]
    bad.sort(key=lambda r: r["policies"]["mixed_budget_online"]["T"] -
             r["policies"]["fifo"]["T"], reverse=True)
    out = []
    for r in bad[:n]:
        case = make_case_from_saved(r)
        pair = run_one_broad(case)
        out.append({
            "id": r["id"], "config": r["config"],
            "fifo_T": r["policies"]["fifo"]["T"],
            "strict_T": r["policies"]["strict"]["T"],
            "trial_T": r["policies"]["trial"]["T"],
            "cap20_T": r["policies"]["cap20"]["T"],
            "new_T": r["policies"]["mixed_budget_online"]["T"],
            "new_minus_fifo": r["policies"]["mixed_budget_online"]["T"] -
            r["policies"]["fifo"]["T"],
            "task4_extra": r["policies"]["mixed_budget_online"]["extra_wait_4gpu"],
            "debt": r["debt"],
            "starts": {p: pair["results"][p]["starts"] for p in POLICIES},
            "traces": {p: pair["results"][p]["trace"] for p in POLICIES},
        })
    return out


def _worst_vs_windows(rows: list[dict[str, Any]], n: int = 3) -> list[dict[str, Any]]:
    bad = [r for r in rows
           if r["policies"]["mixed_budget_online"]["T"] >
           min(r["policies"]["strict"]["T"], r["policies"]["cap20"]["T"])]
    bad.sort(key=lambda r: r["policies"]["mixed_budget_online"]["T"] -
             min(r["policies"]["strict"]["T"], r["policies"]["cap20"]["T"]),
             reverse=True)
    out = []
    for r in bad[:n]:
        case = make_case_from_saved(r)
        pair = run_one_broad(case)
        out.append({
            "id": r["id"], "config": r["config"],
            "strict_T": r["policies"]["strict"]["T"],
            "cap20_T": r["policies"]["cap20"]["T"],
            "trial_T": r["policies"]["trial"]["T"],
            "new_T": r["policies"]["mixed_budget_online"]["T"],
            "starts": {p: pair["results"][p]["starts"] for p in POLICIES},
            "traces": {p: pair["results"][p]["trace"] for p in POLICIES},
        })
    return out


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("mode", nargs="?", default="all",
                    choices=("manifest", "checks", "all", "replay"))
    ap.add_argument("--progress", type=int, default=100)
    ap.add_argument("--case-index", type=int, default=None)
    args = ap.parse_args(argv[1:])
    if args.mode == "manifest":
        write_protocol()
        print(f"wrote {PROTOCOL_PATH}")
        return 0
    if args.mode == "replay":
        rows, _ = load_saved_broad()
        _require(args.case_index is not None and 0 <= args.case_index < len(rows),
                 "bad --case-index")
        case = make_case_from_saved(rows[args.case_index])
        pair = run_one_broad(case)
        print(json.dumps({
            "id": rows[args.case_index]["id"], "config": case.meta,
            "metrics": {p: {k: v for k, v in m.items() if not k.startswith("_")}
                        for p, m in pair["metrics"].items()},
            "debt": pair["debt"],
            "starts": {p: pair["results"][p]["starts"] for p in POLICIES},
        }, ensure_ascii=False, indent=2, sort_keys=True))
        return 0
    checks = run_controls()
    if args.mode == "checks":
        print("all mixed-budget checks passed")
        print(json.dumps(checks, indent=2, sort_keys=True))
        return 0
    rows_saved, fingerprint = load_saved_broad()
    if not os.path.exists(PROTOCOL_PATH):
        write_protocol()
    started = datetime.now(timezone.utc)
    broad = run_broad(rows_saved, args.progress)
    summary = _summarize(broad["rows"], POLICIES)
    boot = [_bootstrap(broad["rows"], "mixed_budget_online", ref, metric)
            for ref in ("fifo", "strict", "cap20", "trial")
            for metric in ("T", "pooled_idle_pp")]
    points = {
        ref: (summary["mixed_budget_online"]["idle_pooled"] -
              summary[ref]["idle_pooled"]) * 100.0
        for ref in ("fifo", "strict", "cap20", "trial")}
    for ref in points:
        e = next(x for x in boot if x["ref"] == ref and
                 x["metric"] == "pooled_idle_pp")
        _require(abs(e["point_estimate"] - points[ref]) < 1e-9,
                 f"bootstrap point mismatch {ref}")
    tails = {}
    for p in POLICIES:
        waits = []
        extra = []
        for r in broad["rows"]:
            waits.extend(r["_waits"][p][4])
            extra.extend(r["_extra4"][p])
        tails[p] = {"wait4": _tail(waits), "extra4": _tail(extra)}
    report = {
        "schema": "scheduling_mixed_budget_online/v1",
        "generated_at": started.isoformat(),
        "command": " ".join([sys.executable] + sys.argv),
        "protocol": PROTOCOL_PATH,
        "dataset_fingerprint": fingerprint,
        "broad": {
            "attempted": len(rows_saved),
            "valid": len(broad["rows"]), "invalid": len(broad["invalid"]),
            "invalid_cases": broad["invalid"],
            "parity": broad["parity"],
            "elapsed_seconds": round(broad["elapsed_seconds"], 3),
            "cpu_ms_by_policy": {k: round(v, 3) for k, v in broad["cpu_ms"].items()},
            "summary": summary,
            "by_missing": _group(broad["rows"], "missing_rate"),
            "by_stratum": _group(broad["rows"], "stratum"),
            "by_scale": _group(broad["rows"], "scale"),
            "by_runtime": _group(broad["rows"], "runtime"),
            "bootstrap": boot,
            "pooled_idle_points": points,
            "tails": tails,
            "debt": _debt_aggregate(broad["rows"]),
            "sensitivity": _sensitivity_summary(broad["sensitivity_rows"]),
            "sensitivity_cpu_ms": broad["sensitivity_cpu_ms"],
            "actual_fifo_regressions": _actual_fifo_regressions(broad["rows"]),
            "worst_vs_windows": _worst_vs_windows(broad["rows"]),
            "per_case": [{k: v for k, v in r.items() if not k.startswith("_")}
                         for r in broad["rows"]],
        },
        "persistent_horizon": [
            _horizon_run(horizon_case_1(), 50),
            _horizon_run(horizon_case_2(), 50),
            _horizon_run(horizon_case_3(), 50),
        ],
        "checks": checks,
        "budget_unsupported": "Old fixed-anchor budget requires finite timeouts and MAX_WAITING<=8; not run on N=40 or None-timeout workloads.",
        "limitations": protocol_dict(fingerprint)["limitations"],
        "bootstrap_assertions": [
            {"ref": ref,
             "point_estimate": next(x for x in boot if x["ref"] == ref and
                                    x["metric"] == "pooled_idle_pp")["point_estimate"],
             "reported_point": points[ref], "ok": True}
            for ref in ("fifo", "strict", "cap20", "trial")],
    }
    os.makedirs(RESULT_DIR, exist_ok=True)
    with open(REPORT_PATH, "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False, sort_keys=True)
        f.write("\n")
    with open(CSV_PATH, "w", newline="", encoding="utf-8") as f:
        fields = ["id", "stratum", "base_seed", "missing_rate", "k_actual",
                  "fifo_T", "strict_T", "trial_T", "cap20_T", "new_T",
                  "new_minus_fifo", "fifo_idle", "new_idle",
                  "new_extra4_max", "new_extra4_positive_n",
                  "new_debt_positive", "new_saturated", "new_max_ratio"]
        w = csv.DictWriter(f, fieldnames=fields)
        w.writeheader()
        for r in broad["rows"]:
            c = r["config"]; p = r["policies"]["mixed_budget_online"]
            d = r["debt"]
            w.writerow({
                "id": r["id"], "stratum": c["stratum"],
                "base_seed": c["base_seed"], "missing_rate": c["missing_rate"],
                "k_actual": c["k_actual"],
                "fifo_T": r["policies"]["fifo"]["T"],
                "strict_T": r["policies"]["strict"]["T"],
                "trial_T": r["policies"]["trial"]["T"],
                "cap20_T": r["policies"]["cap20"]["T"],
                "new_T": p["T"],
                "new_minus_fifo": p["T"] - r["policies"]["fifo"]["T"],
                "fifo_idle": r["policies"]["fifo"]["idle"],
                "new_idle": p["idle"],
                "new_extra4_max": p["extra_wait_4gpu"]["max"],
                "new_extra4_positive_n": p["extra_wait_4gpu"]["positive_n"],
                "new_debt_positive": d["debt_positive"],
                "new_saturated": d["saturated"],
                "new_max_ratio": d["max_ratio"],
            })
    print(f"\nwrote {REPORT_PATH}")
    print(f"wrote {CSV_PATH}")
    print(f"broad valid={len(broad['rows'])} invalid={len(broad['invalid'])} "
          f"parity={broad['parity']['checked']} mismatches={len(broad['parity']['mismatches'])}")
    print("summary:")
    for p in POLICIES:
        x = summary[p]
        print(f"  {p:<20} T={x['T_mean']:.2f} idle={x['idle_pooled']*100:.2f}% "
              f"chgF={x['T_change_pct_vs_fifo']:+.2f}% "
              f"w/t/l={x['win_vs_fifo']}/{x['tie_vs_fifo']}/{x['loss_vs_fifo']} "
              f"extra4 affected={x['extra4_affected_fraction']*100:.2f}% "
              f"p99+={x['extra4_p99_positive']} max={x['extra4_max']}")
    print("bootstrap:", boot)
    print("debt:", report["broad"]["debt"])
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
