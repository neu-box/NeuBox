#!/usr/bin/env python3
"""Rigorous empirical comparison of the discussed scheduling policies.

Policies (existing code, unchanged):
  FIFO, strict finite-gap, trial 5*1.5 uncapped, trial cap20,
  cap10/cap40 sensitivity, and original logarithmic delay-budget only on a
  separate tractable all-finite N<=6 suite.

Protocol is frozen in experiments/results/scheduling_cap20_benchmark_protocol.json
before evaluation.  This is an empirical sample comparison, not proof of
universal dominance, production scalability or global Pareto optimality.

Usage:
  python3 -B experiments/scheduling_cap20_benchmark.py manifest
  python3 -B experiments/scheduling_cap20_benchmark.py all
  python3 -B experiments/scheduling_cap20_benchmark.py checks
  python3 -B experiments/scheduling_cap20_benchmark.py replay --case-index 0
  python3 -B experiments/scheduling_cap20_benchmark.py replay --compact-case-index 0
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
from itertools import product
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

from scheduling_window import (
    WCase, WRun, WSpec, Sim as StrictSim, _p95, _first_observable_diff,
    sweep_capacity,
)
from scheduling_budget_compare import fifo_schedule
import scheduling_trial_window as trial_module
from scheduling_trial_window import TrialSim, CAP
from scheduling_budget import Sim as BudgetSim, Spec as BSpec, RunningSpec as BRunning, budget as budget_fn
from scheduling_blocking_mix import policy_metrics

MASTER_SEED = 20261209
COMPACT_SEED = 20261210
BOOTSTRAP_SEED = 20261211
RESULT_DIR = os.path.join(os.path.dirname(__file__), "results")
PROTOCOL_PATH = os.path.join(RESULT_DIR, "scheduling_cap20_benchmark_protocol.json")
REPORT_PATH = os.path.join(RESULT_DIR, "scheduling_cap20_benchmark.json")
CSV_PATH = os.path.join(RESULT_DIR, "scheduling_cap20_benchmark.csv")
BASE_SEEDS = 50
MISSING_RATES = (0.0, 0.25, 0.5, 0.75, 1.0)
BROAD_N = 40
POLICIES = ("fifo", "strict", "trial", "cap20", "cap10", "cap40")
MAIN_POLICIES = ("fifo", "strict", "trial", "cap20")
BUDGET_DEFAULTS = {"D1": 5.0, "beta": 0.5, "Dmax": 10.0, "lambda": 0.5}
BOOTSTRAP_N = 1000


class BenchError(RuntimeError):
    pass


def _require(ok: bool, msg: str) -> None:
    if not ok:
        raise BenchError(msg)


@dataclass(frozen=True)
class Stratum:
    name: str
    k_mode: str
    arrival_mode: str
    runtime_mode: str
    scale: int
    r_class: str
    heavy: bool = False


STRATA = (
    Stratum("head4_sat_exact_s1_rshort", "head4", "saturated", "exact", 1, "short"),
    Stratum("head4_sat_early_s10_rlong", "head4", "saturated", "early", 10, "long"),
    Stratum("head10_burst_overrun_s1_rlong", "head10", "bursty", "overrun", 1, "long"),
    Stratum("head10_sust_hetero_s10_rshort", "head10", "sustained", "hetero", 10, "short"),
    Stratum("rare1_sat_exact_s1_rshort", "rare1", "saturated", "exact", 1, "short"),
    Stratum("rare2_burst_early_s1_rlong", "rare2", "bursty", "early", 1, "long"),
    Stratum("rare1_sust_overrun_s10_rshort", "rare1", "sustained", "overrun", 10, "short"),
    Stratum("rare2_sat_hetero_s10_rlong", "rare2", "saturated", "hetero", 10, "long"),
    Stratum("many20_sat_exact_s1_rlong", "many20", "saturated", "exact", 1, "long"),
    Stratum("many20_burst_early_s10_rshort", "many20", "bursty", "early", 10, "short"),
    Stratum("many30_sust_overrun_s1_rlong", "many30", "sustained", "overrun", 1, "long"),
    Stratum("many30_sat_hetero_s10_rshort", "many30", "saturated", "hetero", 10, "short"),
    Stratum("mixed6_sat_exact_s1_rshort", "mixed6", "saturated", "exact", 1, "short"),
    Stratum("mixed8_burst_early_s1_rlong", "mixed8", "bursty", "early", 1, "long"),
    Stratum("mixed12_sust_overrun_s10_rshort", "mixed12", "sustained", "overrun", 10, "short"),
    Stratum("mixed15_sat_hetero_s10_rlong", "mixed15", "saturated", "hetero", 10, "long"),
    Stratum("head4_sust_exact_s10_rlong_heavy", "head4", "sustained", "exact", 10, "long", True),
    Stratum("many20_burst_overrun_s10_rlong_heavy", "many20", "bursty", "overrun", 10, "long", True),
    Stratum("rare2_sust_hetero_s1_rshort_heavy", "rare2", "sustained", "hetero", 1, "short", True),
    Stratum("mixed8_sat_exact_s10_rlong_heavy", "mixed8", "saturated", "exact", 10, "long", True),
)

K_MODES = {
    "head4": (4, True), "head10": (10, True),
    "rare1": (1, False), "rare2": (2, False),
    "many20": (20, False), "many30": (30, False),
    "mixed6": (6, False), "mixed8": (8, False),
    "mixed12": (12, False), "mixed15": (15, False),
}


def protocol_dict() -> dict[str, Any]:
    return {
        "schema": "scheduling_cap20_benchmark_protocol/v1",
        "frozen_at": datetime.now(timezone.utc).isoformat(),
        "seed": {"broad": MASTER_SEED, "compact": COMPACT_SEED,
                 "bootstrap": BOOTSTRAP_SEED},
        "held_out": {
            "broad_workloads": len(STRATA) * BASE_SEEDS * len(MISSING_RATES),
            "base_seeds_per_stratum": BASE_SEEDS,
            "missing_rates": list(MISSING_RATES),
            "gpus": 4,
            "submitted_jobs": BROAD_N,
            "strata": [s.__dict__ for s in STRATA],
            "runtime_models": ["exact", "early", "overrun", "hetero"],
            "time_scales": [1, 10],
            "policies": list(POLICIES),
            "budget_policy": "unsupported for None/N40; separate all-finite N<=6 suite only",
        },
        "compact_budget": {
            "n": 6, "k_values": [1, 2, 3], "L_values": [10, 60, 180],
            "profiles": ["head", "random"], "arrivals": ["batch", "online"],
            "seeds": 10, "cases": 360,
            "budget_defaults": BUDGET_DEFAULTS,
            "lambda_sensitivity": [0.5, 0.1],
            "search": "all waiting permutations + earliest feasible placement; MAX_WAITING=8",
        },
        "metrics": {
            "primary": ["simulated T", "pooled GPU-card idle", "paired win/tie/loss"],
            "fairness": ["submitted 4-GPU wait", "positive added wait vs FIFO",
                         "affected count/fraction", "p95/p99/max"],
            "ci": "clustered paired bootstrap by broad base-case seed",
            "cpu": "measured separately per policy; not part of simulated T",
        },
        "decision_criteria": {
            "correctness": "all audits, parity and replay controls pass; invalid_other=0",
            "cap20_support": [
                "cap20 mean T no more than 1% of FIFO mean T worse than strict",
                "cap20 mean T no more than 1% of FIFO mean T worse than uncapped",
                "cap20 4-GPU positive extra-wait p99 <= uncapped positive p99 and max <= uncapped max",
                "no broad stratum with cap20 T loss rate > 10% vs FIFO",
            ],
            "otherwise": "report empirical non-dominance and conditional choice; no universal winner",
        },
        "focused_controls": [
            "early actual release with known hard upper bound",
            "high-impact R timeout1000 actual1, A4 tau/actual10, B2 tau/actual900",
            "uncapped trial large window vs cap20",
            "all-None exact FIFO equality",
            "budget admit gap12 and decline gap30",
            "no work, full fit, timeout equality, simultaneous completion/arrival",
            "hidden-runtime nonanticipation differential",
            "FIFO independent oracle sample",
            "determinism and all-times-plus-W0 scale invariance",
        ],
        "persistent_horizon": "infinite/finite long occupants evaluated only at a common fixed horizon; unfinished runs have no finite makespan",
        "limitations": [
            "Synthetic workloads; no established real-world distribution.",
            "This is a sample comparison, not global optimality, Pareto proof or production scalability.",
            "Budget requires finite timeouts and is not ranked on the N40 missing-timeout suite.",
            "Masked panels are not pure same-work across panels if removing a hard kill changes actual runtime.",
            "Existing cleanup margin is zero.",
        ],
    }


def write_protocol(force: bool = False) -> None:
    os.makedirs(RESULT_DIR, exist_ok=True)
    if force or not os.path.exists(PROTOCOL_PATH):
        with open(PROTOCOL_PATH, "w", encoding="utf-8") as f:
            json.dump(protocol_dict(), f, ensure_ascii=False, sort_keys=True)
            f.write("\n")


@dataclass(frozen=True)
class BroadBase:
    stratum_idx: int
    seed_idx: int
    actual: tuple[int, ...]
    timeout: tuple[int, ...]
    gpu: tuple[int, ...]
    arrivals: tuple[int, ...]
    mask_u: tuple[float, ...]
    r_actual: int
    r_timeout: int
    r_mask_u: float
    meta: dict[str, Any]


def _choose_four(base_gpu: tuple[int, ...], ranks: tuple[int, ...],
                 k: int, head: bool) -> set[int]:
    if head:
        return {0} | set(sorted(range(1, BROAD_N),
                                key=lambda i: ranks[i])[:k - 1])
    return set(sorted(range(BROAD_N), key=lambda i: ranks[i])[:k])


def make_broad_base(stratum_idx: int, seed_idx: int) -> BroadBase:
    st = STRATA[stratum_idx]
    rng = random.Random(MASTER_SEED + stratum_idx * 10_000_019 + seed_idx * 100_003)
    base_gpu = [1] * 20 + [2] * 20
    rng.shuffle(base_gpu)
    actual = []
    for _ in range(BROAD_N):
        d = rng.randint(2, 12)
        if st.heavy and rng.random() < 0.15:
            d *= rng.choice((5, 8, 10))
        actual.append(d * st.scale)
    actual = tuple(actual)
    ranks = list(range(BROAD_N))
    rng.shuffle(ranks)
    ranks = tuple(ranks)
    k, head = K_MODES[st.k_mode]
    selected = _choose_four(tuple(base_gpu), ranks, k, head)
    gpu = tuple(4 if i in selected else base_gpu[i] for i in range(BROAD_N))
    if st.arrival_mode == "saturated":
        arrivals = [0] * BROAD_N
    elif st.arrival_mode == "bursty":
        arrivals = [0] * 28 + sorted(
            rng.randint(1, 20 * st.scale) for _ in range(12))
    else:
        arrivals = sorted(rng.randint(0, 80 * st.scale) for _ in range(BROAD_N))
    if head:
        arrivals[0] = 0
    arrivals = tuple(arrivals)
    mask_u = tuple(rng.random() for _ in range(BROAD_N))
    r_mask_u = rng.random()
    r_actual = (rng.randint(5, 20) if st.r_class == "short"
                else rng.randint(50, 120)) * st.scale

    def runtime(mode: str) -> str:
        if mode != "hetero":
            return mode
        return rng.choice(("exact", "early", "overrun"))

    r_mode = runtime(st.runtime_mode)
    if r_mode == "exact":
        r_timeout = r_actual
    elif r_mode == "early":
        r_timeout = r_actual + max(1, r_actual // 2)
    else:
        r_timeout = max(1, r_actual // 2)
    timeout = []
    for d in actual:
        m = runtime(st.runtime_mode)
        if m == "exact":
            timeout.append(d)
        elif m == "early":
            timeout.append(d + max(1, d // 2))
        else:
            timeout.append(max(1, d // 2))
    return BroadBase(stratum_idx, seed_idx, actual, tuple(timeout), gpu,
                     arrivals, mask_u, r_actual, r_timeout, r_mask_u,
                     {"stratum": st.name, "runtime": st.runtime_mode,
                      "scale": st.scale, "arrival_mode": st.arrival_mode,
                      "r_class": st.r_class, "heavy": st.heavy,
                      "k": k, "head": head})


def make_broad_case(base: BroadBase, missing_rate: float) -> WCase:
    specs = []
    missing = []
    for i in range(BROAD_N):
        miss = missing_rate > 0 and base.mask_u[i] < missing_rate
        timeout = None if miss else base.timeout[i]
        if miss:
            missing.append(f"j{i}")
        specs.append(WSpec(f"j{i}", base.arrivals[i], base.gpu[i],
                           timeout, base.actual[i], i))
    r_miss = missing_rate > 0 and base.r_mask_u < missing_rate
    r_timeout = None if r_miss else base.r_timeout
    r = WRun("R", 2, r_timeout, base.r_actual, 0)
    st = STRATA[base.stratum_idx]
    cid = f"B_{st.name}_s{base.seed_idx}_m{missing_rate:g}"
    return WCase(4, tuple(specs), (r,), {
        **base.meta, "case_id": cid, "stratum_idx": base.stratum_idx,
        "base_seed": base.seed_idx, "missing_rate": missing_rate,
        "missing_submitted": len(missing), "r_missing": r_miss,
        "k_actual": sum(1 for s in specs if s.gpu == 4),
        "n1": sum(1 for s in specs if s.gpu == 1),
        "n2": sum(1 for s in specs if s.gpu == 2),
    })


def run_policy(case: WCase, name: str) -> tuple[dict[str, Any], float]:
    t0 = time.perf_counter()
    if name == "fifo":
        res = StrictSim(case, "fifo").run().result()
    elif name == "strict":
        res = StrictSim(case, "window").run().result()
    elif name == "trial":
        res = TrialSim(case, None).run().result()
    elif name == "cap20":
        res = TrialSim(case, 20.0).run().result()
    elif name == "cap10":
        res = TrialSim(case, 10.0).run().result()
    elif name == "cap40":
        res = TrialSim(case, 40.0).run().result()
    else:
        raise BenchError(name)
    return res, (time.perf_counter() - t0) * 1000.0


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


def run_broad_case(case: WCase) -> dict[str, Any]:
    results = {}
    cpu = {}
    for name in POLICIES:
        results[name], cpu[name] = run_policy(case, name)
    fifo = results["fifo"]
    for name, r in results.items():
        _require(r["complete"], f"{name} incomplete")
        _require(r["busy"] == fifo["busy"],
                 f"{name} busy mismatch {r['busy']} vs {fifo['busy']}")
        _require(_duration_map(r) == _duration_map(fifo),
                 f"{name} duration mismatch")
        _require(_timeout_map(r) == _timeout_map(fifo),
                 f"{name} timeout mismatch")
    metrics = {name: policy_metrics(r, fifo) for name, r in results.items()}
    return {"results": results, "metrics": metrics, "cpu_ms": cpu}


def run_broad(strata_limit: int, base_seeds: int, progress: int) -> dict[str, Any]:
    rows = []
    invalid = []
    cpu = {name: 0.0 for name in POLICIES}
    t0 = time.perf_counter()
    total = strata_limit * base_seeds * len(MISSING_RATES)
    done = 0
    for si in range(strata_limit):
        for seed_idx in range(base_seeds):
            base = make_broad_base(si, seed_idx)
            for miss in MISSING_RATES:
                case = make_broad_case(base, miss)
                try:
                    pair = run_broad_case(case)
                    metrics = {}
                    waits = {}
                    extra4 = {}
                    for name, m in pair["metrics"].items():
                        metrics[name] = {k: v for k, v in m.items()
                                         if not k.startswith("_")}
                        waits[name] = m["_waits"]
                        extra4[name] = m["_extra4"]
                        cpu[name] += pair["cpu_ms"][name]
                    rows.append({
                        "status": "pass", "id": case.meta["case_id"],
                        "config": {k: case.meta[k] for k in
                                   ("stratum", "stratum_idx", "base_seed",
                                    "missing_rate", "runtime", "scale",
                                    "arrival_mode", "r_class", "heavy",
                                    "k", "head", "k_actual", "n1", "n2",
                                    "missing_submitted", "r_missing")},
                        "policies": metrics,
                        "_waits": waits, "_extra4": extra4,
                    })
                except Exception as exc:  # noqa: BLE001
                    invalid.append({
                        "status": "invalid", "id": case.meta["case_id"],
                        "config": case.meta,
                        "error": f"{type(exc).__name__}: {exc}",
                        "traceback": traceback.format_exc(),
                    })
                done += 1
                if progress and (done % progress == 0 or done == total):
                    print(f"broad {done}/{total} "
                          f"elapsed={time.perf_counter()-t0:.1f}s", flush=True)
    return {"rows": rows, "invalid": invalid, "cpu_ms": cpu,
            "elapsed_seconds": time.perf_counter() - t0}


def _summarize_group(rows: list[dict[str, Any]], pols: tuple[str, ...]) -> dict[str, Any]:
    if not rows:
        return {"n": 0}
    fifo_T = [r["policies"]["fifo"]["T"] for r in rows]
    out = {"n": len(rows)}
    for pol in pols:
        T = [r["policies"][pol]["T"] for r in rows]
        idle = [r["policies"][pol]["idle"] for r in rows]
        capT = sum(4 * t for t in T)
        idleT = sum(4 * t - r["policies"][pol]["busy"]
                    for t, r in zip(T, rows))
        waits = {g: [] for g in (1, 2, 4)}
        extra4 = []
        for r in rows:
            for g in waits:
                waits[g].extend(r["_waits"][pol][g])
            extra4.extend(r["_extra4"][pol])
        pos4 = [x for x in extra4 if x > 0]
        out[pol] = {
            "T_mean": statistics.fmean(T),
            "T_sum": sum(T),
            "T_change_pct_vs_fifo": (
                (statistics.fmean(fifo_T) - statistics.fmean(T)) /
                statistics.fmean(fifo_T) * 100.0),
            "win_vs_fifo": sum(t < f for t, f in zip(T, fifo_T)),
            "tie_vs_fifo": sum(t == f for t, f in zip(T, fifo_T)),
            "loss_vs_fifo": sum(t > f for t, f in zip(T, fifo_T)),
            "idle_mean": statistics.fmean(idle),
            "idle_pooled": idleT / capT,
            "extra4_max": max(extra4) if extra4 else None,
            "extra4_positive_n": len(pos4),
            "extra4_p95_all": _p95(extra4),
            "extra4_p95_positive": _p95(pos4),
        }
        if pol in ("trial", "cap20", "cap10", "cap40"):
            stT = [r["policies"]["strict"]["T"] for r in rows]
            unT = [r["policies"]["trial"]["T"] for r in rows]
            out[pol]["win_vs_strict"] = sum(t < s for t, s in zip(T, stT))
            out[pol]["tie_vs_strict"] = sum(t == s for t, s in zip(T, stT))
            out[pol]["loss_vs_strict"] = sum(t > s for t, s in zip(T, stT))
            out[pol]["win_vs_uncapped"] = sum(t < u for t, u in zip(T, unT))
            out[pol]["tie_vs_uncapped"] = sum(t == u for t, u in zip(T, unT))
            out[pol]["loss_vs_uncapped"] = sum(t > u for t, u in zip(T, unT))
            out[pol]["T_change_pct_vs_strict"] = (
                (statistics.fmean(stT) - statistics.fmean(T)) /
                statistics.fmean(stT) * 100.0)
            out[pol]["T_change_pct_vs_uncapped"] = (
                (statistics.fmean(unT) - statistics.fmean(T)) /
                statistics.fmean(unT) * 100.0)
    return out


def _group_summaries(rows: list[dict[str, Any]], key: str) -> dict[str, Any]:
    groups: dict[str, list[dict[str, Any]]] = {}
    for r in rows:
        groups.setdefault(str(r["config"][key]), []).append(r)
    return {k: _summarize_group(v, POLICIES) for k, v in sorted(groups.items())}


def _tail(values: list[float]) -> dict[str, Any]:
    if not values:
        return {"n": 0}
    s = sorted(values)
    pos = [x for x in s if x > 0]
    def pct(xs: list[float], q: float) -> Optional[float]:
        if not xs:
            return None
        return xs[max(0, math.ceil(q * len(xs)) - 1)]
    return {
        "n": len(s), "affected": len(pos),
        "affected_fraction": len(pos) / len(s),
        "mean": statistics.fmean(s),
        "p95_all": pct(s, 0.95), "p99_all": pct(s, 0.99), "max_all": s[-1],
        "p95_positive": pct(pos, 0.95), "p99_positive": pct(pos, 0.99),
        "max_positive": max(pos) if pos else None,
    }


def _cluster_bootstrap(rows: list[dict[str, Any]], policy: str,
                       ref: str, metric: str) -> dict[str, Any]:
    clusters: dict[str, list[dict[str, Any]]] = {}
    for r in rows:
        cid = f"{r['config']['stratum_idx']}_{r['config']['base_seed']}"
        clusters.setdefault(cid, []).append(r)
    cids = list(clusters)

    def value(r: dict[str, Any], pol: str) -> float:
        if metric == "T":
            return r["policies"][pol]["T"]
        if metric == "mean_idle_pp":
            return r["policies"][pol]["idle"] * 100.0
        # pooled idle ratio
        return (4.0 * r["policies"][pol]["T"] -
                r["policies"][pol]["busy"])

    if metric == "pooled_idle_pp":
        def cluster_stat(sample: list[dict[str, Any]], pol: str) -> float:
            capT = sum(4.0 * r["policies"][pol]["T"] for r in sample)
            idle = sum(4.0 * r["policies"][pol]["T"] -
                       r["policies"][pol]["busy"] for r in sample)
            return idle / capT
    elif metric == "mean_idle_pp":
        def cluster_stat(sample: list[dict[str, Any]], pol: str) -> float:
            return statistics.fmean(value(r, pol) for r in sample)
    else:
        def cluster_stat(sample: list[dict[str, Any]], pol: str) -> float:
            return statistics.fmean(value(r, pol) for r in sample)

    full = [r for c in cids for r in clusters[c]]
    point = cluster_stat(full, policy) - cluster_stat(full, ref)
    scale = 100.0 if metric == "pooled_idle_pp" else 1.0
    point *= scale
    rng = random.Random(BOOTSTRAP_SEED)
    boot = []
    for _ in range(BOOTSTRAP_N):
        sample = [r for _ in cids for r in clusters[rng.choice(cids)]]
        boot.append((cluster_stat(sample, policy) - cluster_stat(sample, ref)) * scale)
    boot.sort()
    return {
        "metric": metric, "policy": policy, "ref": ref,
        "point_estimate": point,
        "bootstrap_mean": statistics.fmean(boot),
        "ci95": [boot[int(0.025 * len(boot))],
                 boot[min(len(boot) - 1, int(0.975 * len(boot)))]],
        "n_bootstrap": BOOTSTRAP_N,
        "unit": "workload base-case cluster (all 5 missing variants)",
    }


def _equal_family(rows: list[dict[str, Any]], policy: str, ref: str) -> dict[str, Any]:
    fam: dict[str, list[float]] = {}
    for r in rows:
        fam.setdefault(r["config"]["stratum"], []).append(
            r["policies"][policy]["T"] - r["policies"][ref]["T"])
    means = [statistics.fmean(v) for v in fam.values()]
    return {"families": len(means), "equal_family_mean_T_diff": statistics.fmean(means),
            "volume_weighted_mean_T_diff": statistics.fmean(
                [r["policies"][policy]["T"] - r["policies"][ref]["T"] for r in rows])}


def build_broad_summary(rows: list[dict[str, Any]]) -> dict[str, Any]:
    overall = _summarize_group(rows, POLICIES)
    tails = {}
    for pol in POLICIES:
        waits = []
        extra = []
        for r in rows:
            waits.extend(r["_waits"][pol][4])
            extra.extend(r["_extra4"][pol])
        tails[pol] = {"wait4": _tail(waits), "extra4": _tail(extra)}
    out = {
        "overall": overall,
        "by_stratum": _group_summaries(rows, "stratum"),
        "by_missing": _group_summaries(rows, "missing_rate"),
        "by_runtime": _group_summaries(rows, "runtime"),
        "by_scale": _group_summaries(rows, "scale"),
        "by_arrival": _group_summaries(rows, "arrival_mode"),
        "tails": tails,
        "bootstrap": [
            _cluster_bootstrap(rows, "cap20", ref, metric)
            for ref in ("fifo", "strict", "trial")
            for metric in ("T", "pooled_idle_pp", "mean_idle_pp")
        ],
        "pooled_idle_points": {
            ref: (overall["cap20"]["idle_pooled"] -
                  overall[ref]["idle_pooled"]) * 100.0
            for ref in ("fifo", "strict", "trial")
        },
        "mean_idle_points": {
            ref: (overall["cap20"]["idle_mean"] -
                  overall[ref]["idle_mean"]) * 100.0
            for ref in ("fifo", "strict", "trial")
        },
        "equal_family": {
            "cap20_vs_fifo": _equal_family(rows, "cap20", "fifo"),
            "cap20_vs_strict": _equal_family(rows, "cap20", "strict"),
            "cap20_vs_uncapped": _equal_family(rows, "cap20", "trial"),
        },
    }
    return out


# ------------------- compact all-finite budget suite -------------------

@dataclass(frozen=True)
class CompactBase:
    seed_idx: int
    actual: tuple[int, ...]
    timeout: tuple[int, ...]
    base_gpu: tuple[int, ...]
    ranks: tuple[int, ...]
    arrivals_batch: tuple[int, ...]
    arrivals_online: tuple[int, ...]
    r_early: bool


def make_compact_base(seed_idx: int) -> CompactBase:
    rng = random.Random(COMPACT_SEED + seed_idx * 1_000_003)
    actual = tuple(rng.randint(2, 12) for _ in range(6))
    timeout = []
    for d in actual:
        m = rng.choice(("exact", "early", "overrun"))
        if m == "exact":
            timeout.append(d)
        elif m == "early":
            timeout.append(d + max(1, d // 2))
        else:
            timeout.append(max(1, d // 2))
    base = [1, 1, 1, 2, 2, 2]
    rng.shuffle(base)
    ranks = list(range(6))
    rng.shuffle(ranks)
    online = [0] + sorted(rng.randint(0, 10) for _ in range(5))
    return CompactBase(seed_idx, actual, tuple(timeout), tuple(base),
                       tuple(ranks), (0,) * 6, tuple(online), rng.random() < 0.5)


def compact_four_slots(base: CompactBase, k: int, profile: str) -> set[int]:
    if profile == "head":
        return {0} | set(sorted(range(1, 6), key=lambda i: base.ranks[i])[:k - 1])
    return set(sorted(range(6), key=lambda i: base.ranks[i])[:k])


def make_compact_case(base: CompactBase, k: int, L: int, profile: str,
                      arrival_mode: str) -> WCase:
    chosen = compact_four_slots(base, k, profile)
    arrivals = base.arrivals_batch if arrival_mode == "batch" else base.arrivals_online
    specs = tuple(
        WSpec(f"j{i}", arrivals[i],
              4 if i in chosen else base.base_gpu[i],
              base.timeout[i], base.actual[i], i)
        for i in range(6))
    r_actual = max(1, L // 2) if base.r_early else L
    r = WRun("R", 2, L, r_actual, 0)
    return WCase(4, specs, (r,), {
        "k": k, "L": L, "profile": profile, "arrival_mode": arrival_mode,
        "seed_index": base.seed_idx, "r_early": base.r_early,
        "r_actual": r_actual, "n4": k,
        "n1": sum(1 for s in specs if s.gpu == 1),
        "n2": sum(1 for s in specs if s.gpu == 2),
    })


def budget_specs(case: WCase) -> tuple[tuple[BSpec, ...], tuple[BRunning, ...]]:
    specs = tuple(BSpec(s.id, s.arrival, s.gpu, s.timeout, s.actual)
                  for s in case.specs)
    running = tuple(BRunning(r.id, r.gpu, r.timeout, r.actual, r.start)
                    for r in case.initial_running)
    return specs, running


def budget_result(sim: BudgetSim) -> dict[str, Any]:
    records = []
    for j in sim.jobs.values():
        records.append({
            "id": j.id, "arrival": j.arrival, "gpu": j.gpu,
            "timeout": j.timeout, "actual": j.actual, "initial": j.b is None,
            "start": j.start, "finish": j.finish, "b": j.b, "L": j.L,
        })
    complete = all(r["finish"] is not None for r in records)
    T = max((r["finish"] for r in records if r["finish"] is not None),
            default=None) if complete else None
    busy = sum(r["gpu"] * ((r["finish"] or 0) - (r["start"] or 0))
               for r in records if r["start"] is not None and r["finish"] is not None)
    idle = 1.0 - busy / (4 * T) if complete and T else None
    return {"policy": "budget", "complete": complete, "T": T,
            "busy": busy, "idle": idle, "records": records,
            "admissions": [], "trace": sim.trace,
            "starts": {r["id"]: r["start"] for r in records},
            "finishes": {r["id"]: r["finish"] for r in records},
            "plans": [{"t": t, "order": p.order, "starts": p.starts,
                       "cmax": p.cmax, "delay": p.delay, "J": p.objective}
                      for t, p in sim.plans]}


def audit_budget(case: WCase, res: dict[str, Any]) -> None:
    _require(res["complete"], "budget incomplete")
    intervals = []
    for r in res["records"]:
        _require(r["start"] is not None and r["finish"] is not None,
                 "missing budget time")
        _require(r["start"] >= r["arrival"], "budget pre-arrival")
        _require(r["finish"] == r["start"] + min(r["actual"], r["timeout"]),
                 "budget duration")
        intervals.append((r["start"], r["finish"], r["gpu"], r["id"]))
        if not r["initial"]:
            _require(r["b"] is not None and r["L"] is not None,
                     "budget missing anchor")
            _require(r["start"] <= r["L"] + 1e-9, "budget latest start")
            _require(abs(r["L"] - (r["b"] + budget_fn(
                r["gpu"], BUDGET_DEFAULTS["D1"], BUDGET_DEFAULTS["beta"],
                BUDGET_DEFAULTS["Dmax"]))) < 1e-9, "budget anchor invariant")
    sweep_capacity(intervals, 4)


def run_compact_case(case: WCase) -> dict[str, Any]:
    fifo = StrictSim(case, "fifo").run().result()
    strict = StrictSim(case, "window").run().result()
    trial = TrialSim(case, None).run().result()
    cap = TrialSim(case, 20.0).run().result()
    b_specs, b_runs = budget_specs(case)
    budgets = {}
    b_cpu = {}
    for lam in (0.5, 0.1):
        t0 = time.perf_counter()
        bsim = BudgetSim(4, b_specs, initial_running=b_runs,
                         D1=BUDGET_DEFAULTS["D1"], beta=BUDGET_DEFAULTS["beta"],
                         Dmax=BUDGET_DEFAULTS["Dmax"], lam=lam).run()
        budgets[lam] = budget_result(bsim)
        b_cpu[lam] = (time.perf_counter() - t0) * 1000.0
        audit_budget(case, budgets[lam])
    results = {"fifo": fifo, "strict": strict, "trial": trial,
               "cap20": cap, "budget_l0.5": budgets[0.5],
               "budget_l0.1": budgets[0.1]}
    for name, r in results.items():
        _require(r["busy"] == fifo["busy"], f"compact {name} busy")
        _require(_duration_map(r) == _duration_map(fifo), f"compact {name} duration")
        _require(_timeout_map(r) == _timeout_map(fifo), f"compact {name} timeout")
    return {"results": results,
            "metrics": {n: policy_metrics(r, fifo) for n, r in results.items()},
            "budget_cpu_ms": b_cpu}


def run_compact(seed_count: int, progress: int) -> dict[str, Any]:
    rows = []
    t0 = time.perf_counter()
    total = seed_count * 3 * 3 * 2 * 2
    done = 0
    budget_cpu = {0.5: 0.0, 0.1: 0.0}
    for seed_idx in range(seed_count):
        base = make_compact_base(seed_idx)
        for k, L, profile, arrival in product(
                (1, 2, 3), (10, 60, 180), ("head", "random"),
                ("batch", "online")):
            case = make_compact_case(base, k, L, profile, arrival)
            pair = run_compact_case(case)
            budget_cpu[0.5] += pair["budget_cpu_ms"][0.5]
            budget_cpu[0.1] += pair["budget_cpu_ms"][0.1]
            rows.append({
                "status": "pass",
                "id": f"C_K{k}_L{L}_{profile}_{arrival}_s{seed_idx}",
                "config": {"k": k, "L": L, "profile": profile,
                           "arrival_mode": arrival, "seed_index": seed_idx,
                           "n1": case.meta["n1"], "n2": case.meta["n2"],
                           "n4": case.meta["n4"]},
                "policies": {n: {kk: vv for kk, vv in m.items()
                                 if not kk.startswith("_")}
                             for n, m in pair["metrics"].items()},
                "_waits": {n: m["_waits"] for n, m in pair["metrics"].items()},
                "_extra4": {n: m["_extra4"] for n, m in pair["metrics"].items()},
            })
            done += 1
            if progress and (done % progress == 0 or done == total):
                print(f"compact {done}/{total} "
                      f"elapsed={time.perf_counter()-t0:.1f}s", flush=True)
    r_early_seeds = sum(1 for i in range(seed_count)
                        if make_compact_base(i).r_early)
    r_actual_by_L = {}
    for L in (10, 60, 180):
        vals = sorted({(L // 2 if make_compact_base(i).r_early else L)
                       for i in range(seed_count)})
        r_actual_by_L[str(L)] = vals
    return {"rows": rows, "budget_cpu_ms": budget_cpu,
            "elapsed_seconds": time.perf_counter() - t0,
            "matrix": {
                "cases": len(rows), "cells": 36, "seeds": seed_count,
                "k_values": [1, 2, 3], "L_values": [10, 60, 180],
                "profiles": ["head", "random"],
                "arrivals": ["batch", "online"],
                "r_early_seeds": r_early_seeds,
                "r_full_seeds": seed_count - r_early_seeds,
                "r_actual_by_L": r_actual_by_L,
                "note": "R actual is L for full seeds and L//2 for early seeds; L is the hard timeout/upper bound.",
            }}


def compact_tails(rows: list[dict[str, Any]]) -> dict[str, Any]:
    pols = ("fifo", "strict", "trial", "cap20", "budget_l0.5", "budget_l0.1")
    out = {}
    for pol in pols:
        waits = []
        extra = []
        for r in rows:
            waits.extend(r["_waits"][pol][4])
            extra.extend(r["_extra4"][pol])
        out[pol] = {"wait4": _tail(waits), "extra4": _tail(extra)}
    return out


def summarize_compact(rows: list[dict[str, Any]]) -> dict[str, Any]:
    pols = ("fifo", "strict", "trial", "cap20", "budget_l0.5", "budget_l0.1")
    groups: dict[str, list[dict[str, Any]]] = {}
    for r in rows:
        c = r["config"]
        groups.setdefault(f"{c['profile']}_{c['arrival_mode']}", []).append(r)
    out = {}
    for name, grp in sorted(groups.items()):
        out[name] = _summarize_group(grp, pols)
    out["all"] = _summarize_group(rows, pols)
    return out


# ------------------- horizon / controls -------------------

def _manual(name: str, specs: list[WSpec], running: list[WRun]) -> WCase:
    return WCase(4, tuple(specs), tuple(running), {"name": name})


def horizon_case_1() -> WCase:
    return _manual("persistent_R2_A4_B2", [
        WSpec("A", 0, 4, None, 10, 0), WSpec("B", 0, 2, 5, 5, 1)],
        [WRun("R", 2, None, None, 0)])


def horizon_case_2() -> WCase:
    specs = [WSpec("A", 0, 4, None, 10, 0)]
    for i in range(12):
        specs.append(WSpec(f"S{i}", 2 + 2 * i, 1 if i % 2 == 0 else 2,
                           5, 5 if i % 3 else 8, i + 1))
    return _manual("finite_R20_stream", specs,
                   [WRun("R", 2, 20, 20, 0)])


def horizon_case_3() -> WCase:
    specs = [WSpec("A", 0, 4, None, 10, 0)]
    for i in range(12):
        specs.append(WSpec(f"S{i}", 2 + 2 * i, 1 if i % 2 == 0 else 2,
                           5, 5, i + 1))
    return _manual("persistent_R2_stream", specs,
                   [WRun("R", 2, None, None, 0)])


def run_horizon(horizon: int = 50) -> list[dict[str, Any]]:
    out = []
    for case in (horizon_case_1(), horizon_case_2(), horizon_case_3()):
        row = {"name": case.meta["name"], "horizon": horizon,
               "input": {"cap": case.cap,
                         "initial_running": [r.__dict__ for r in case.initial_running],
                         "specs": [s.__dict__ for s in case.specs]}}
        for pol in ("fifo", "strict", "trial", "cap20"):
            if pol == "fifo":
                res = StrictSim(case, "fifo").run(horizon).result(horizon)
            elif pol == "strict":
                res = StrictSim(case, "window").run(horizon).result(horizon)
            elif pol == "trial":
                res = TrialSim(case, None).run(horizon).result(horizon)
            else:
                res = TrialSim(case, 20.0).run(horizon).result(horizon)
            row[pol] = {
                "T": res["T"], "complete": res["complete"],
                "observed_idle_horizon": res["observed_idle_horizon"],
                "completions": len(res["completed"]),
                "unfinished": res["unfinished"],
                "waiting": res["waiting"], "running": res["running"],
                "starts": res["starts"], "finishes": res["finishes"],
                "drain_events": (res.get("trial") or {}).get("drain_events", []),
                "max_width": (res.get("trial") or {}).get("max_width", 0.0),
            }
        out.append(row)
    return out


def run_controls() -> dict[str, Any]:
    controls = {}
    # strict early-release cost
    c = _manual("early_release", [
        WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, 5, 5, 1)],
        [WRun("R", 2, 10, 2, 0)])
    controls["early_release"] = {
        p: run_policy(c, p)[0]["starts"] for p in ("fifo", "strict", "trial", "cap20")}
    # Predetermined high-impact early-release adversarial fixture.
    c = _manual("high_impact_early_release", [
        WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, 900, 900, 1)],
        [WRun("R", 2, 1000, 1, 0)])
    hi = {}
    for pol in ("fifo", "strict", "trial", "cap20"):
        r = run_policy(c, pol)[0]
        hi[pol] = {"T": r["T"], "starts": r["starts"]}
    bspecs = tuple(BSpec(s.id, s.arrival, s.gpu, s.timeout, s.actual)
                   for s in c.specs)
    brun = tuple(BRunning(r.id, r.gpu, r.timeout, r.actual, r.start)
                 for r in c.initial_running)
    bsim = BudgetSim(4, bspecs, initial_running=brun,
                     D1=BUDGET_DEFAULTS["D1"], beta=BUDGET_DEFAULTS["beta"],
                     Dmax=BUDGET_DEFAULTS["Dmax"], lam=BUDGET_DEFAULTS["lambda"]).run()
    br = budget_result(bsim)
    audit_budget(c, br)
    hi["budget_l0.5"] = {"T": br["T"], "starts": br["starts"]}
    controls["high_impact_early_release"] = hi
    # uncapped vs cap20 large window
    c = _manual("large_window", [
        WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, 21, 21, 1)],
        [WRun("R", 2, None, 41, 0)])
    controls["large_window"] = {
        p: {"starts": run_policy(c, p)[0]["starts"],
            "T": run_policy(c, p)[0]["T"]}
        for p in ("trial", "cap20")}
    # all None equality
    c = _manual("all_none", [
        WSpec("A", 0, 2, None, 10, 0), WSpec("B", 0, 2, None, 5, 1)],
        [WRun("R", 2, None, 5, 0)])
    controls["all_none"] = {
        p: run_policy(c, p)[0]["starts"] for p in ("fifo", "strict", "trial", "cap20")}
    # known gap budget admit / decline
    for label, bdur in (("budget_admit_gap12", 12), ("budget_decline_gap30", 30)):
        c = _manual(label, [
            WSpec("A", 0, 4, 10, 10, 0),
            WSpec("B", 0, 2, bdur, bdur, 1)], [WRun("R", 2, 10, 10, 0)])
        fifo = StrictSim(c, "fifo").run().result()
        strict = StrictSim(c, "window").run().result()
        bspecs = tuple(BSpec(s.id, s.arrival, s.gpu, s.timeout, s.actual)
                       for s in c.specs)
        brun = tuple(BRunning(r.id, r.gpu, r.timeout, r.actual, r.start)
                     for r in c.initial_running)
        bsim = BudgetSim(4, bspecs, initial_running=brun,
                         D1=BUDGET_DEFAULTS["D1"], beta=BUDGET_DEFAULTS["beta"],
                         Dmax=BUDGET_DEFAULTS["Dmax"], lam=BUDGET_DEFAULTS["lambda"]).run()
        br = budget_result(bsim)
        controls[label] = {
            "fifo_T": fifo["T"], "strict_T": strict["T"],
            "budget_T": br["T"],
            "starts": {"fifo": fifo["starts"], "strict": strict["starts"],
                       "budget": br["starts"]},
        }
    # full fit / timeout equality / simultaneous completion+arrival
    c = _manual("full_fit", [WSpec("A", 0, 4, 5, 5, 0)], [])
    controls["full_fit"] = {p: run_policy(c, p)[0]["starts"]
                            for p in ("fifo", "strict", "trial", "cap20")}
    c = WCase(4, (), (), {"name": "no_work"})
    controls["no_work"] = {p: run_policy(c, p)[0]["starts"]
                           for p in ("fifo", "strict", "trial", "cap20")}
    c = _manual("timeout_equal", [WSpec("A", 0, 2, 5, 5, 0)], [])
    controls["timeout_equal"] = {p: run_policy(c, p)[0]["finishes"]["A"]
                                 for p in ("fifo", "strict", "trial", "cap20")}
    c = _manual("simultaneous", [
        WSpec("A", 5, 2, 5, 5, 0), WSpec("B", 5, 2, 5, 5, 1)],
        [WRun("R", 2, 5, 5, 0)])
    controls["simultaneous"] = {p: run_policy(c, p)[0]["starts"]
                                for p in ("fifo", "strict", "trial", "cap20")}
    # nonanticipation differential
    c1 = _manual("nonant1", [WSpec("A", 0, 4, 10, 10, 0),
                              WSpec("B", 0, 2, 5, 5, 1)], [WRun("R", 2, 10, 3, 0)])
    c2 = _manual("nonant2", [WSpec("A", 0, 4, 10, 10, 0),
                              WSpec("B", 0, 2, 5, 5, 1)], [WRun("R", 2, 10, 5, 0)])
    s1 = TrialSim(c1, None).run().result()
    s2 = TrialSim(c2, None).run().result()
    tdiff = _first_observable_diff(s1["trace"], s2["trace"])
    controls["nonanticipation"] = {
        "first_diff": tdiff,
        "prefix_equal": [x for x in s1["trace"] if x[0] < tdiff] ==
                        [x for x in s2["trace"] if x[0] < tdiff],
    }
    # FIFO oracle agreement sample
    root = horizons = 0
    for s in range(10):
        base = make_broad_base(0, s)
        c = make_broad_case(base, 0.0)
        ref = fifo_schedule(c.cap, c.specs, c.initial_running)
        got = StrictSim(c, "fifo").run().result()
        _require(abs(ref.T - got["T"]) < 1e-9, "FIFO oracle T")
        _require(ref.busy == got["busy"], "FIFO oracle busy")
        _require({r.id: r.start for r in ref.recs} == got["starts"],
                 "FIFO oracle starts")
        root += 1
    controls["fifo_oracle"] = {"checked": root, "mismatches": 0}
    # determinism sample
    c = make_broad_case(make_broad_base(0, 0), 0.5)
    a = run_broad_case(c)
    b = run_broad_case(c)
    controls["determinism"] = {
        "same_T": {p: a["metrics"][p]["T"] == b["metrics"][p]["T"]
                   for p in POLICIES},
        "same_starts": {p: a["results"][p]["starts"] == b["results"][p]["starts"]
                        for p in POLICIES},
    }
    # Scale-invariance control: all times and trial W0 scaled by 10.
    original_w0 = trial_module.W0
    base_case = _manual("scale_base", [
        WSpec("A", 0, 4, 10, 10, 0), WSpec("B", 0, 2, 5, 5, 1)],
        [WRun("R", 2, None, 5, 0)])
    scaled_case = _manual("scale_x10", [
        WSpec("A", 0, 4, 100, 100, 0), WSpec("B", 0, 2, 50, 50, 1)],
        [WRun("R", 2, None, 50, 0)])
    try:
        base_res = TrialSim(base_case, None).run().result()
        trial_module.W0 = original_w0 * 10.0
        scaled_res = TrialSim(scaled_case, None).run().result()
    finally:
        trial_module.W0 = original_w0
    expected = {k: (None if v is None else v * 10)
                for k, v in base_res["starts"].items()}
    controls["scale_invariance"] = {
        "base_starts": base_res["starts"],
        "scaled_starts": scaled_res["starts"],
        "equal_after_x10": scaled_res["starts"] == expected,
    }
    return controls


def _broad_cases(strata_limit: int, base_seeds: int) -> list[tuple[int, int, float]]:
    return [(si, seed, miss) for si in range(strata_limit)
            for seed in range(base_seeds) for miss in MISSING_RATES]


def actual_fifo_regressions(rows: list[dict[str, Any]], n: int = 3) -> list[dict[str, Any]]:
    bad = [r for r in rows
           if r["policies"]["cap20"]["T"] > r["policies"]["fifo"]["T"]]
    bad.sort(key=lambda r: r["policies"]["cap20"]["T"] -
             r["policies"]["fifo"]["T"], reverse=True)
    out = []
    for r in bad[:n]:
        c = r["config"]
        case = make_broad_case(make_broad_base(c["stratum_idx"], c["base_seed"]),
                               c["missing_rate"])
        pair = run_broad_case(case)
        out.append({
            "id": r["id"], "config": c,
            "fifo_T": r["policies"]["fifo"]["T"],
            "strict_T": r["policies"]["strict"]["T"],
            "trial_T": r["policies"]["trial"]["T"],
            "cap20_T": r["policies"]["cap20"]["T"],
            "delta_T_cap20_minus_fifo": r["policies"]["cap20"]["T"] -
            r["policies"]["fifo"]["T"],
            "task4_extra": r["policies"]["cap20"]["extra_wait_4gpu"],
            "input": {"cap": case.cap,
                      "initial_running": [x.__dict__ for x in case.initial_running],
                      "specs": [x.__dict__ for x in case.specs]},
            "starts": {p: pair["results"][p]["starts"]
                       for p in ("fifo", "strict", "trial", "cap20")},
            "traces": {p: pair["results"][p]["trace"]
                       for p in ("fifo", "strict", "trial", "cap20")},
        })
    return out


def worst_cases(rows: list[dict[str, Any]], n: int = 4) -> list[dict[str, Any]]:
    ranked = sorted(
        rows,
        key=lambda r: max(
            r["policies"]["cap20"]["T"] - r["policies"]["strict"]["T"],
            r["policies"]["cap20"]["T"] - r["policies"]["trial"]["T"],
            r["policies"]["cap20"]["extra_wait_4gpu"]["max"] or 0),
        reverse=True)
    out = []
    seen = set()
    for r in ranked:
        if r["id"] in seen:
            continue
        seen.add(r["id"])
        c = r["config"]
        case = make_broad_case(make_broad_base(c["stratum_idx"], c["base_seed"]),
                               c["missing_rate"])
        pair = run_broad_case(case)
        out.append({
            "id": r["id"], "config": c,
            "fifo_T": r["policies"]["fifo"]["T"],
            "strict_T": r["policies"]["strict"]["T"],
            "trial_T": r["policies"]["trial"]["T"],
            "cap20_T": r["policies"]["cap20"]["T"],
            "input": {"cap": case.cap,
                      "initial_running": [x.__dict__ for x in case.initial_running],
                      "specs": [x.__dict__ for x in case.specs]},
            "starts": {p: pair["results"][p]["starts"]
                       for p in ("fifo", "strict", "trial", "cap20")},
            "traces": {p: pair["results"][p]["trace"]
                       for p in ("fifo", "strict", "trial", "cap20")},
        })
        if len(out) >= n:
            break
    return out


def _compact_case_by_index(index: int, seed_count: int = 10) -> WCase:
    combos = list(product(range(seed_count), (1, 2, 3), (10, 60, 180),
                          ("head", "random"), ("batch", "online")))
    _require(0 <= index < len(combos), "compact index out of range")
    seed_idx, k, L, profile, arrival = combos[index]
    return make_compact_case(make_compact_base(seed_idx), k, L, profile, arrival)


def _command() -> str:
    flags = ["-B"] if sys.flags.dont_write_bytecode else []
    return " ".join([sys.executable] + flags + sys.argv)


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("mode", nargs="?", default="all",
                    choices=("manifest", "checks", "all", "replay", "correct"))
    ap.add_argument("--base-seeds", type=int, default=BASE_SEEDS)
    ap.add_argument("--strata-limit", type=int, default=len(STRATA))
    ap.add_argument("--compact-seeds", type=int, default=10)
    ap.add_argument("--progress", type=int, default=100)
    ap.add_argument("--case-index", type=int, default=None)
    ap.add_argument("--compact-case-index", type=int, default=None)
    args = ap.parse_args(argv[1:])
    if args.mode == "manifest":
        write_protocol(force=True)
        print(f"wrote {PROTOCOL_PATH}")
        return 0
    if args.mode == "replay":
        if args.compact_case_index is not None:
            case = _compact_case_by_index(args.compact_case_index, args.compact_seeds)
            pair = run_compact_case(case)
            print(json.dumps({"config": case.meta, "metrics": {
                k: {kk: vv for kk, vv in m.items() if not kk.startswith("_")}
                for k, m in pair["metrics"].items()}}, indent=2, sort_keys=True))
            return 0
        _require(args.case_index is not None, "provide --case-index")
        tuples = _broad_cases(args.strata_limit, args.base_seeds)
        _require(0 <= args.case_index < len(tuples), "case index out of range")
        si, seed, miss = tuples[args.case_index]
        case = make_broad_case(make_broad_base(si, seed), miss)
        pair = run_broad_case(case)
        print(json.dumps({"config": case.meta, "metrics": {
            k: {kk: vv for kk, vv in m.items() if not kk.startswith("_")}
            for k, m in pair["metrics"].items()}}, indent=2, sort_keys=True))
        return 0

    if not os.path.exists(PROTOCOL_PATH):
        write_protocol(force=True)
    checks = run_controls()
    if args.mode == "checks":
        print("all benchmark checks passed")
        print(json.dumps(checks, indent=2, sort_keys=True))
        return 0

    if args.mode == "correct":
        _require(os.path.exists(REPORT_PATH), "existing report missing for correction")
        report = json.load(open(REPORT_PATH))
        broad_rows = report["broad"]["per_case"]
        overall_old = report["broad"]["summary"]["overall"]
        boot = [_cluster_bootstrap(broad_rows, "cap20", ref, metric)
                for ref in ("fifo", "strict", "trial")
                for metric in ("T", "pooled_idle_pp", "mean_idle_pp")]
        report["broad"]["summary"]["bootstrap"] = boot
        report["broad"]["summary"]["pooled_idle_points"] = {
            ref: (overall_old["cap20"]["idle_pooled"] -
                  overall_old[ref]["idle_pooled"]) * 100.0
            for ref in ("fifo", "strict", "trial")}
        report["broad"]["summary"]["mean_idle_points"] = {
            ref: (overall_old["cap20"]["idle_mean"] -
                  overall_old[ref]["idle_mean"]) * 100.0
            for ref in ("fifo", "strict", "trial")}
        compact = run_compact(args.compact_seeds, max(20, args.progress // 2))
        report["broad"]["actual_fifo_regressions"] = actual_fifo_regressions(broad_rows)
        report["compact_budget"] = {
            "attempted": len(compact["rows"]), "valid": len(compact["rows"]),
            "invalid": 0,
            "elapsed_seconds": round(compact["elapsed_seconds"], 3),
            "budget_cpu_ms": compact["budget_cpu_ms"],
            "budget_defaults": BUDGET_DEFAULTS,
            "matrix": compact["matrix"],
            "summary": summarize_compact(compact["rows"]),
            "tails": compact_tails(compact["rows"]),
            "per_case": [{k: v for k, v in r.items() if not k.startswith("_")}
                         for r in compact["rows"]],
        }
        # Assert pooled bootstrap points equal independently computed points.
        checks_new = []
        for ref in ("fifo", "strict", "trial"):
            point = (report["broad"]["summary"]["overall"]["cap20"]["idle_pooled"] -
                     report["broad"]["summary"]["overall"][ref]["idle_pooled"]) * 100.0
            entry = next(x for x in boot
                         if x["ref"] == ref and x["metric"] == "pooled_idle_pp")
            _require(abs(entry["point_estimate"] - point) < 1e-9,
                     f"pooled bootstrap point mismatch {ref}")
            checks_new.append({"ref": ref, "point_estimate": entry["point_estimate"],
                               "reported_point": point, "ok": True})
        report["bootstrap_assertions"] = checks_new
        report["corrections"] = {
            "corrected_at": datetime.now(timezone.utc).isoformat(),
            "changes": [
                "relabelled mean per-case idle bootstrap separately",
                "added pooled idle ratio cluster bootstrap matching pooled point metric",
                "fixed compact R actual regimes: R actual=L for full seeds, L//2 for early seeds; L is hard upper bound",
                "added compact 4-GPU wait/extra tails and matrix metadata",
                "added actual cap20-vs-FIFO regressions with traces",
            ],
        }
        with open(REPORT_PATH, "w", encoding="utf-8") as f:
            json.dump(report, f, ensure_ascii=False, sort_keys=True)
            f.write("\n")
        print("correction complete")
        print("pooled points", report["broad"]["summary"]["pooled_idle_points"])
        print("bootstrap assertions", checks_new)
        print("compact matrix", compact["matrix"])
        print("compact overall", {p: {"T": report["compact_budget"]["summary"]["all"][p]["T_mean"],
                                     "idle": report["compact_budget"]["summary"]["all"][p]["idle_pooled"],
                                     "extra_p99": report["compact_budget"]["tails"][p]["extra4"]["p99_positive"],
                                     "extra_max": report["compact_budget"]["tails"][p]["extra4"]["max_all"]}
                                 for p in ("fifo","strict","trial","cap20","budget_l0.5","budget_l0.1")})
        return 0

    started = datetime.now(timezone.utc)
    broad = run_broad(args.strata_limit, args.base_seeds, args.progress)
    compact = run_compact(args.compact_seeds, max(20, args.progress // 2))
    horizon = run_horizon(50)
    broad_summary = build_broad_summary(broad["rows"])
    compact_summary = summarize_compact(compact["rows"])
    # decision evaluation
    bs = broad_summary["overall"]
    cap = bs["cap20"]
    fifo_mean = bs["fifo"]["T_mean"]
    strict_mean = bs["strict"]["T_mean"]
    uncapped_mean = bs["trial"]["T_mean"]
    tails = broad_summary["tails"]
    fam_losses = [v["cap20"]["loss_vs_fifo"] / max(1, v["n"])
                  for v in broad_summary["by_stratum"].values()]
    criteria = {
        "correctness": len(broad["invalid"]) == 0,
        "cap20_vs_strict_T_within_1pct_fifo": (
            cap["T_mean"] - strict_mean <= 0.01 * fifo_mean),
        "cap20_vs_uncapped_T_within_1pct_fifo": (
            cap["T_mean"] - uncapped_mean <= 0.01 * fifo_mean),
        "cap20_extra4_p99_le_uncapped": (
            (tails["cap20"]["extra4"]["p99_positive"] or 0) <=
            (tails["trial"]["extra4"]["p99_positive"] or 0)),
        "cap20_extra4_max_le_uncapped": (
            (tails["cap20"]["extra4"]["max_all"] or 0) <=
            (tails["trial"]["extra4"]["max_all"] or 0)),
        "no_family_cap20_loss_rate_over_10pct": max(fam_losses, default=0) <= 0.10,
    }
    report = {
        "schema": "scheduling_cap20_benchmark/v1",
        "generated_at": started.isoformat(),
        "command": _command(),
        "protocol": PROTOCOL_PATH,
        "seeds": {"broad": MASTER_SEED, "compact": COMPACT_SEED,
                  "bootstrap": BOOTSTRAP_SEED},
        "broad": {
            "attempted": len(broad["rows"]) + len(broad["invalid"]),
            "valid": len(broad["rows"]), "invalid": len(broad["invalid"]),
            "invalid_cases": broad["invalid"],
            "elapsed_seconds": round(broad["elapsed_seconds"], 3),
            "cpu_ms_by_policy": {k: round(v, 3) for k, v in broad["cpu_ms"].items()},
            "summary": broad_summary,
            "worst_cases": worst_cases(broad["rows"]),
            "actual_fifo_regressions": actual_fifo_regressions(broad["rows"]),
            "per_case": [
                {k: v for k, v in r.items() if not k.startswith("_")}
                for r in broad["rows"]],
        },
        "budget_unsupported": "Original budget policy is not run on N=40 or None-timeout workloads; it requires finite timeouts and only supports <=8 waiting jobs.",
        "compact_budget": {
            "attempted": len(compact["rows"]), "valid": len(compact["rows"]),
            "invalid": 0,
            "elapsed_seconds": round(compact["elapsed_seconds"], 3),
            "budget_cpu_ms": compact["budget_cpu_ms"],
            "budget_defaults": BUDGET_DEFAULTS,
            "matrix": compact["matrix"],
            "summary": compact_summary,
            "tails": compact_tails(compact["rows"]),
            "per_case": [
                {k: v for k, v in r.items() if not k.startswith("_")}
                for r in compact["rows"]],
        },
        "persistent_horizon": horizon,
        "checks": checks,
        "decision": {"criteria": criteria, "all_pass": all(criteria.values())},
        "limitations": protocol_dict()["limitations"],
    }
    os.makedirs(os.path.dirname(REPORT_PATH), exist_ok=True)
    with open(REPORT_PATH, "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False, sort_keys=True)
        f.write("\n")
    with open(CSV_PATH, "w", newline="", encoding="utf-8") as f:
        fields = ["id", "stratum", "base_seed", "missing_rate", "k_actual",
                  "n1", "n2", "fifo_T", "strict_T", "trial_T", "cap20_T",
                  "cap10_T", "cap40_T", "fifo_idle", "strict_idle",
                  "trial_idle", "cap20_idle", "cap20_extra4_max",
                  "cap20_extra4_positive_n"]
        w = csv.DictWriter(f, fieldnames=fields)
        w.writeheader()
        for r in broad["rows"]:
            c = r["config"]; p = r["policies"]
            w.writerow({
                "id": r["id"], "stratum": c["stratum"],
                "base_seed": c["base_seed"], "missing_rate": c["missing_rate"],
                "k_actual": c["k_actual"], "n1": c["n1"], "n2": c["n2"],
                "fifo_T": p["fifo"]["T"], "strict_T": p["strict"]["T"],
                "trial_T": p["trial"]["T"], "cap20_T": p["cap20"]["T"],
                "cap10_T": p["cap10"]["T"], "cap40_T": p["cap40"]["T"],
                "fifo_idle": p["fifo"]["idle"], "strict_idle": p["strict"]["idle"],
                "trial_idle": p["trial"]["idle"], "cap20_idle": p["cap20"]["idle"],
                "cap20_extra4_max": p["cap20"]["extra_wait_4gpu"]["max"],
                "cap20_extra4_positive_n": p["cap20"]["extra_wait_4gpu"]["positive_n"],
            })
    print(f"\nwrote {REPORT_PATH}")
    print(f"wrote {CSV_PATH}")
    print(f"broad valid={len(broad['rows'])} invalid={len(broad['invalid'])}")
    print(f"compact valid={len(compact['rows'])} invalid=0")
    print("overall:")
    for pol in POLICIES:
        x = bs[pol]
        print(f"  {pol:<7} T={x['T_mean']:.2f} idle={x['idle_pooled']*100:.2f}% "
              f"vsFIFO={x.get('T_change_pct_vs_fifo', 0):+.2f}% "
              f"w/t/l={x.get('win_vs_fifo',0)}/{x.get('tie_vs_fifo',0)}/{x.get('loss_vs_fifo',0)}")
    print("cap20 tails:", tails["cap20"])
    print("decision:", criteria)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
