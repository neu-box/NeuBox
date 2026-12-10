#!/usr/bin/env python3
"""Compare prior policies on stronger 4-GPU blocking workloads.

Part 1 (read-only): extract strict finite-gap vs FIFO from the saved 1200-case
scheduling_blocking_mix.json.

Part 2 (new compact paired run): original logarithmic delay-budget engine
(scheduling_budget.py) vs FIFO vs strict finite-gap on N=6 all-known blocking
fixtures.  The original budget engine is used unchanged.  It requires every
timeout to be finite, so missing-timeout panels are intentionally not claimed.

The budget search enumerates all waiting-queue permutations with earliest
feasible placement (MAX_WAITING=8).  N=6 is tractable; exactness is only within
that limited candidate space, not globally certified.

Usage:
  python3 -B experiments/scheduling_prior_policies_blocking.py all
  python3 -B experiments/scheduling_prior_policies_blocking.py run --seed-count 2
  python3 -B experiments/scheduling_prior_policies_blocking.py run --case-index 7
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
from itertools import product
import argparse
import csv
import json
import os
import random
import statistics
import sys
import time
from typing import Any, Optional

from scheduling_window import WCase, WRun, WSpec, Sim as StrictSim, _p95, sweep_capacity
from scheduling_budget import (
    Sim as BudgetSim, Spec as BSpec, RunningSpec as BRunning, budget as budget_fn,
)

MASTER = 20261208
RESULT_DIR = os.path.join(os.path.dirname(__file__), "results")
BLOCKING_REPORT = os.path.join(RESULT_DIR, "scheduling_blocking_mix.json")
BLOCKING_K = (1, 2, 4, 10, 20)
N = 6
K_VALUES = (1, 2, 3)
L_VALUES = (10, 60, 180)
PROFILES = ("head", "random")
SEED_COUNT = 10
BUDGET_DEFAULTS = {"D1": 5.0, "beta": 0.5, "Dmax": 10.0, "lambda": 0.5}
BUDGET_LAMBDAS = (0.5, 0.1, 0.0)


class PriorError(RuntimeError):
    pass


def _require(ok: bool, msg: str) -> None:
    if not ok:
        raise PriorError(msg)


# ------------------- Part 1: strict 1200 extraction -------------------

def load_strict_1200(path: str = BLOCKING_REPORT) -> dict[str, Any]:
    data = json.load(open(path))
    _require(data["attempted"] == 1200 and data["valid"] == 1200 and data["invalid"] == 0,
             "saved 1200-case blocking report is not valid")
    _require(len(data["per_case"]) == 1200 and len(data["cells"]) == 120,
             "unexpected saved blocking dimensions")
    cells = {}
    for c in data["cells"]:
        key = (c["k"], c["L"], c["profile"], c["r_mode"], c["missing_rate"])
        cells[key] = c["summary"]
    _require(len(cells) == 120, "duplicate/missing cells")

    def slim(s: dict[str, Any]) -> dict[str, Any]:
        return {
            "fifo": {
                "T_mean": s["fifo"]["T_mean"],
                "idle_pooled": s["fifo"]["idle_pooled"],
                "idle_mean": s["fifo"]["idle_mean"],
            },
            "strict": {
                "T_mean": s["strict"]["T_mean"],
                "T_change_pct_vs_fifo": s["strict"]["T_change_pct_vs_fifo"],
                "win_vs_fifo": s["strict"]["win_vs_fifo"],
                "tie_vs_fifo": s["strict"]["tie_vs_fifo"],
                "loss_vs_fifo": s["strict"]["loss_vs_fifo"],
                "regression_count": s["strict"]["regression_count"],
                "regression_seeds": s["strict"]["regression_seeds"],
                "idle_pooled": s["strict"]["idle_pooled"],
                "idle_mean": s["strict"]["idle_mean"],
                "extra_wait_4gpu": s["strict"]["extra_wait_4gpu"],
                "backfills": s["strict"]["backfills"],
            },
            "fifo_exposure": s["fifo_exposure"],
        }

    selected = {}
    keys = []
    for k, L, profile, r_mode, miss in product(
            BLOCKING_K, L_VALUES, PROFILES, ("known", "unknown"), (0.0, 0.5)):
        if profile == "head" and L == 180:
            keys.append((k, L, profile, r_mode, miss))
        if profile == "head" and k == 1:
            keys.append((k, L, profile, r_mode, miss))
        if profile == "random" and L == 180:
            keys.append((k, L, profile, r_mode, miss))
    for key in sorted(set(keys), key=lambda x: (x[2], x[3], x[4], x[1], x[0])):
        _require(key in cells, f"missing strict cell {key}")
        selected[f"K{key[0]}_L{key[1]}_{key[2]}_{key[3]}_m{key[4]:g}"] = slim(cells[key])
    return {
        "source": path,
        "attempted": data["attempted"],
        "valid": data["valid"],
        "invalid": data["invalid"],
        "selected_cells": selected,
    }


# ------------------- Part 2: compact budget comparison -------------------

@dataclass(frozen=True)
class Latent6:
    seed_index: int
    durations: tuple[int, ...]
    base_gpu: tuple[int, ...]
    ranks: tuple[int, ...]


def make_latent6(seed_index: int) -> Latent6:
    rng = random.Random(MASTER + seed_index * 1_000_003)
    durations = tuple(rng.randint(2, 12) for _ in range(N))
    base = [1, 1, 1, 2, 2, 2]
    rng.shuffle(base)
    ranks = list(range(N))
    rng.shuffle(ranks)
    return Latent6(seed_index, durations, tuple(base), tuple(ranks))


def four_slots6(latent: Latent6, k: int, profile: str) -> set[int]:
    if profile == "head":
        return {0} | set(sorted(range(1, N), key=lambda i: latent.ranks[i])[:k - 1])
    return set(sorted(range(N), key=lambda i: latent.ranks[i])[:k])


def make_wcase(latent: Latent6, k: int, L: int, profile: str) -> WCase:
    _require(1 <= k <= 3, f"bad compact K {k}")
    _require(L in L_VALUES, f"bad compact L {L}")
    _require(profile in PROFILES, f"bad profile {profile}")
    chosen = four_slots6(latent, k, profile)
    specs = []
    for i in range(N):
        gpu = 4 if i in chosen else latent.base_gpu[i]
        dur = latent.durations[i]
        specs.append(WSpec(f"j{i}", 0, gpu, dur, dur, i))
    r = WRun("R", 2, L, L, 0)
    n4 = sum(1 for s in specs if s.gpu == 4)
    _require(n4 == k, "compact K count changed")
    return WCase(4, tuple(specs), (r,), {
        "k": k, "L": L, "profile": profile,
        "seed_index": latent.seed_index,
        "latent_seed": MASTER + latent.seed_index * 1_000_003,
        "n1": sum(1 for s in specs if s.gpu == 1),
        "n2": sum(1 for s in specs if s.gpu == 2),
        "n4": n4,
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
            "timeout": j.timeout, "actual": j.actual,
            "initial": j.b is None,
            "start": j.start, "finish": j.finish,
            "b": j.b, "L": j.L,
        })
    complete = all(r["finish"] is not None for r in records)
    T = max((r["finish"] for r in records if r["finish"] is not None),
            default=None) if complete else None
    busy = sum(r["gpu"] * ((r["finish"] or 0) - (r["start"] or 0))
               for r in records if r["start"] is not None and r["finish"] is not None)
    idle = 1.0 - busy / (4 * T) if complete and T else None
    return {
        "policy": "budget", "complete": complete, "T": T, "busy": busy,
        "idle": idle, "records": records, "trace": sim.trace,
        "plans": [{"t": t, "order": p.order, "starts": p.starts,
                   "cmax": p.cmax, "delay": p.delay, "J": p.objective}
                  for t, p in sim.plans],
        "starts": {r["id"]: r["start"] for r in records},
        "finishes": {r["id"]: r["finish"] for r in records},
    }


def audit_budget(case: WCase, res: dict[str, Any]) -> None:
    _require(res["complete"], "budget run incomplete")
    intervals = []
    for r in res["records"]:
        _require(r["start"] is not None and r["finish"] is not None,
                 f"missing budget times {r['id']}")
        _require(r["start"] >= r["arrival"], f"pre-arrival budget start {r['id']}")
        _require(r["finish"] == r["start"] + r["timeout"],
                 f"budget duration mismatch {r['id']}")
        intervals.append((r["start"], r["finish"], r["gpu"], r["id"]))
        if not r["initial"]:
            _require(r["b"] is not None and r["L"] is not None,
                     f"missing budget anchor {r['id']}")
            _require(r["start"] <= r["L"] + 1e-9,
                     f"budget latest-start violated {r['id']}")
            _require(abs(r["L"] - (r["b"] + budget_fn(
                r["gpu"], BUDGET_DEFAULTS["D1"], BUDGET_DEFAULTS["beta"],
                BUDGET_DEFAULTS["Dmax"]))) < 1e-9,
                f"budget anchor mismatch {r['id']}")
    sweep_capacity(intervals, 4)


def _duration_map(res: dict[str, Any]) -> dict[str, Optional[int]]:
    return {r["id"]: (None if r["start"] is None or r["finish"] is None
                      else r["finish"] - r["start"])
            for r in res["records"]}


def _timeout_map(res: dict[str, Any]) -> dict[str, bool]:
    return {r["id"]: (r["timeout"] is not None and
                      (r["actual"] is None or r["actual"] > r["timeout"]))
            for r in res["records"]}


def policy_metrics(res: dict[str, Any], fifo: dict[str, Any]) -> dict[str, Any]:
    fifo_starts = {r["id"]: r["start"] for r in fifo["records"]}
    waits = {1: [], 2: [], 4: []}
    extra4 = []
    for r in res["records"]:
        if r["initial"] or r["start"] is None:
            continue
        if r["gpu"] in waits:
            waits[r["gpu"]].append(r["start"] - r["arrival"])
        if r["gpu"] == 4:
            fs = fifo_starts.get(r["id"])
            extra4.append(max(0, r["start"] - fs) if fs is not None else 0)
    pos4 = [x for x in extra4 if x > 0]
    return {
        "T": res["T"], "busy": res["busy"], "idle": res["idle"],
        "wait_by_gpu": {
            str(g): {"n": len(v), "mean": statistics.fmean(v) if v else None,
                     "p95": _p95(v)}
            for g, v in waits.items()
        },
        "extra_wait_4gpu": {
            "n_submitted": len(extra4),
            "max": max(extra4) if extra4 else None,
            "p95_all_submitted": _p95(extra4),
            "positive_n": len(pos4),
            "p95_positive": _p95(pos4),
        },
        "backfills": len(res.get("admissions", [])),
        "_result": res,
    }


def run_compact_case(case: WCase) -> dict[str, Any]:
    fifo = StrictSim(case, "fifo").run().result()
    strict = StrictSim(case, "window").run().result()
    b_specs, b_running = budget_specs(case)
    budgets = {}
    for lam in BUDGET_LAMBDAS:
        sim = BudgetSim(4, b_specs, initial_running=b_running,
                        D1=BUDGET_DEFAULTS["D1"], beta=BUDGET_DEFAULTS["beta"],
                        Dmax=BUDGET_DEFAULTS["Dmax"], lam=lam).run()
        breg = budget_result(sim)
        audit_budget(case, breg)
        budgets[lam] = breg
    allres = {"fifo": fifo, "strict": strict}
    for lam, r in budgets.items():
        allres[f"budget_l{lam:g}"] = r
    for name, r in allres.items():
        _require(r["busy"] == fifo["busy"], f"{name} busy mismatch")
        _require(_duration_map(r) == _duration_map(fifo), f"{name} duration mismatch")
        _require(_timeout_map(r) == _timeout_map(fifo), f"{name} timeout mismatch")
    metrics = {name: policy_metrics(r, fifo) for name, r in allres.items()}
    return {"results": allres, "metrics": metrics, "input": {
        "cap": case.cap,
        "initial_running": [r.__dict__ for r in case.initial_running],
        "specs": [s.__dict__ for s in case.specs],
    }}


def compact_workloads(seed_count: int) -> list[WCase]:
    latents = [make_latent6(i) for i in range(seed_count)]
    return [make_wcase(lat, k, L, p)
            for k, L, p in product(K_VALUES, L_VALUES, PROFILES)
            for lat in latents]


def summarize_compact(rows: list[dict[str, Any]], policy: str) -> dict[str, Any]:
    T = [r["policies"][policy]["T"] for r in rows]
    fifo_T = [r["policies"]["fifo"]["T"] for r in rows]
    strict_T = [r["policies"]["strict"]["T"] for r in rows]
    idle = [r["policies"][policy]["idle"] for r in rows]
    capT = sum(4 * r["policies"][policy]["T"] for r in rows)
    idleT = sum(4 * r["policies"][policy]["T"] - r["policies"][policy]["busy"]
                for r in rows)
    extra4 = [r["policies"][policy]["extra_wait_4gpu"] for r in rows]
    # per-case extra summaries cannot be pooled exactly here, but max and positive counts can.
    max_extra = max((e["max"] or 0 for e in extra4), default=0)
    positive_n = sum(e["positive_n"] for e in extra4)
    return {
        "n": len(rows),
        "T_mean": statistics.fmean(T),
        "T_sum": sum(T),
        "T_change_pct_vs_fifo": ((statistics.fmean(fifo_T) - statistics.fmean(T)) /
                                 statistics.fmean(fifo_T) * 100.0),
        "win_vs_fifo": sum(t < f for t, f in zip(T, fifo_T)),
        "tie_vs_fifo": sum(t == f for t, f in zip(T, fifo_T)),
        "loss_vs_fifo": sum(t > f for t, f in zip(T, fifo_T)),
        "win_vs_strict": sum(t < s for t, s in zip(T, strict_T)),
        "tie_vs_strict": sum(t == s for t, s in zip(T, strict_T)),
        "loss_vs_strict": sum(t > s for t, s in zip(T, strict_T)),
        "idle_mean": statistics.fmean(idle),
        "idle_pooled": idleT / capT,
        "extra4_max": max_extra,
        "extra4_positive_n": positive_n,
        "regression_seeds": [r["config"]["seed_index"] for r in rows
                             if r["policies"][policy]["T"] > r["policies"]["fifo"]["T"]],
    }


def run_compact(seed_count: int, progress: int) -> dict[str, Any]:
    workloads = compact_workloads(seed_count)
    rows = []
    t0 = time.perf_counter()
    for i, case in enumerate(workloads):
        pair = run_compact_case(case)
        m = case.meta
        row = {
            "status": "pass",
            "id": f"K{m['k']}_L{m['L']}_{m['profile']}_s{m['seed_index']}",
            "config": m, "policies": pair["metrics"],
            "input": pair["input"],
        }
        rows.append(row)
        if progress and ((i + 1) % progress == 0 or i + 1 == len(workloads)):
            print(f"compact {i+1}/{len(workloads)} "
                  f"elapsed={time.perf_counter()-t0:.1f}s", flush=True)
    grouped: dict[tuple[int, int, str], list[dict[str, Any]]] = {}
    for r in rows:
        c = r["config"]
        grouped.setdefault((c["k"], c["L"], c["profile"]), []).append(r)
    pols = ("fifo", "strict", "budget_l0.5", "budget_l0.1", "budget_l0")
    cells = []
    for key in sorted(grouped, key=lambda x: (x[2], x[1], x[0])):
        k, L, profile = key
        cells.append({
            "k": k, "L": L, "profile": profile,
            "summary": {pol: summarize_compact(grouped[key], pol) for pol in pols},
        })
    return {"rows": rows, "cells": cells,
            "elapsed_seconds": time.perf_counter() - t0}


def control_case(L: int, b_dur: int) -> WCase:
    specs = (WSpec("A", 0, 4, 10, 10, 0),
             WSpec("B", 0, 2, b_dur, b_dur, 1))
    return WCase(4, specs, (WRun("R", 2, L, L, 0),), {"name": f"L{L}_B{b_dur}"})


def run_checks() -> dict[str, Any]:
    strict1200 = load_strict_1200()
    _require(strict1200["valid"] == 1200, "strict1200 not valid")
    latent = make_latent6(0)
    for k in K_VALUES:
        for p in PROFILES:
            c = make_wcase(latent, k, 180, p)
            _require(sum(s.gpu == 4 for s in c.specs) == k, "compact K count")
            _require(all(s.arrival == 0 for s in c.specs), "compact arrival")
            _require(c.initial_running[0].gpu == 2, "compact R gpu")
    _require(any(four_slots6(make_latent6(s), 2, "head") !=
                 four_slots6(make_latent6(s), 2, "random")
                 for s in range(10)),
             "targeted and random selections never differ")
    # Budget defaults and original-engine controls.
    _require(BUDGET_DEFAULTS == {"D1": 5.0, "beta": 0.5,
                                 "Dmax": 10.0, "lambda": 0.5},
             "unexpected original budget defaults")
    admit = run_compact_case(control_case(10, 12))
    decline = run_compact_case(control_case(10, 30))
    _require(admit["results"]["strict"]["T"] == 32, "control strict T")
    _require(admit["results"]["fifo"]["T"] == 32, "control FIFO T")
    _require(admit["results"]["budget_l0.5"]["T"] == 22,
             f"budget did not admit expected >gap task: {admit['results']['budget_l0.5']['T']}")
    _require(decline["results"]["budget_l0.5"]["T"] == 50,
             f"budget did not decline long >gap task: {decline['results']['budget_l0.5']['T']}")
    return {
        "strict_1200": {"valid": strict1200["valid"],
                        "selected_cells": len(strict1200["selected_cells"])},
        "compact_generation": {"n": N, "k_values": K_VALUES,
                               "L_values": L_VALUES, "profiles": PROFILES},
        "budget_defaults": BUDGET_DEFAULTS,
        "contrast_control": {
            "admit": {"fifo_T": admit["results"]["fifo"]["T"],
                      "strict_T": admit["results"]["strict"]["T"],
                      "budget_T": admit["results"]["budget_l0.5"]["T"],
                      "budget_starts": admit["results"]["budget_l0.5"]["starts"]},
            "decline": {"fifo_T": decline["results"]["fifo"]["T"],
                        "strict_T": decline["results"]["strict"]["T"],
                        "budget_T": decline["results"]["budget_l0.5"]["T"],
                        "budget_starts": decline["results"]["budget_l0.5"]["starts"]},
        },
    }


def _print_strict(sel: dict[str, Any]) -> None:
    print("\nStrict finite-gap vs FIFO, selected saved 1200-cell results:")
    for name, s in sel.items():
        print(f"  {name:<42} FIFO T={s['fifo']['T_mean']:.2f} "
              f"strict T={s['strict']['T_mean']:.2f} "
              f"({s['strict']['T_change_pct_vs_fifo']:+.2f}%) "
              f"w/t/l={s['strict']['win_vs_fifo']}/{s['strict']['tie_vs_fifo']}/{s['strict']['loss_vs_fifo']} "
              f"idle={s['strict']['idle_pooled']*100:.1f}%")


def _write_csv(path: str, rows: list[dict[str, Any]]) -> None:
    fields = ["id", "k", "L", "profile", "seed_index", "n1", "n2", "n4",
              "fifo_T", "strict_T", "budget_l0.5_T", "budget_l0.1_T",
              "budget_l0_T", "strict_T_minus_fifo", "budget05_T_minus_fifo",
              "fifo_idle", "strict_idle", "budget05_idle",
              "strict_extra4_max", "strict_extra4_positive_n",
              "budget05_extra4_max", "budget05_extra4_positive_n"]
    with open(path, "w", newline="", encoding="utf-8") as f:
        w = csv.DictWriter(f, fieldnames=fields)
        w.writeheader()
        for r in rows:
            c = r["config"]
            p = r["policies"]
            w.writerow({
                "id": r["id"], "k": c["k"], "L": c["L"],
                "profile": c["profile"], "seed_index": c["seed_index"],
                "n1": c["n1"], "n2": c["n2"], "n4": c["n4"],
                "fifo_T": p["fifo"]["T"], "strict_T": p["strict"]["T"],
                "budget_l0.5_T": p["budget_l0.5"]["T"],
                "budget_l0.1_T": p["budget_l0.1"]["T"],
                "budget_l0_T": p["budget_l0"]["T"],
                "strict_T_minus_fifo": p["strict"]["T"] - p["fifo"]["T"],
                "budget05_T_minus_fifo": p["budget_l0.5"]["T"] - p["fifo"]["T"],
                "fifo_idle": p["fifo"]["idle"],
                "strict_idle": p["strict"]["idle"],
                "budget05_idle": p["budget_l0.5"]["idle"],
                "strict_extra4_max": p["strict"]["extra_wait_4gpu"]["max"],
                "strict_extra4_positive_n": p["strict"]["extra_wait_4gpu"]["positive_n"],
                "budget05_extra4_max": p["budget_l0.5"]["extra_wait_4gpu"]["max"],
                "budget05_extra4_positive_n": p["budget_l0.5"]["extra_wait_4gpu"]["positive_n"],
            })


def _print_compact(cells: list[dict[str, Any]]) -> None:
    print("\nCompact N=6 budget vs FIFO/strict:")
    for c in cells:
        s = c["summary"]
        print(f"  K={c['k']} L={c['L']:<3} {c['profile']:<6} "
              f"FIFO={s['fifo']['T_mean']:.2f} strict={s['strict']['T_mean']:.2f} "
              f"budget.5={s['budget_l0.5']['T_mean']:.2f} "
              f"({s['budget_l0.5']['T_change_pct_vs_fifo']:+.1f}% vs FIFO) "
              f"w/t/l={s['budget_l0.5']['win_vs_fifo']}/{s['budget_l0.5']['tie_vs_fifo']}/{s['budget_l0.5']['loss_vs_fifo']} "
              f"vsStrict={s['budget_l0.5']['win_vs_strict']}/{s['budget_l0.5']['tie_vs_strict']}/{s['budget_l0.5']['loss_vs_strict']}")


def _command() -> str:
    flags = ["-B"] if sys.flags.dont_write_bytecode else []
    return " ".join([sys.executable] + flags + sys.argv)


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("mode", nargs="?", default="all",
                    choices=("all", "checks", "run", "demo"))
    ap.add_argument("--seed-count", type=int, default=SEED_COUNT)
    ap.add_argument("--output", default=os.path.join(
        RESULT_DIR, "scheduling_prior_policies_blocking.json"))
    ap.add_argument("--csv", default=os.path.join(
        RESULT_DIR, "scheduling_prior_policies_blocking.csv"))
    ap.add_argument("--progress", type=int, default=50)
    ap.add_argument("--case-index", type=int, default=None)
    args = ap.parse_args(argv[1:])

    strict1200 = load_strict_1200()
    checks = run_checks()
    if args.mode == "checks":
        print("all prior-policy checks passed")
        print(json.dumps(checks, indent=2, sort_keys=True))
        return 0

    workloads = compact_workloads(args.seed_count)
    if args.case_index is not None:
        _require(0 <= args.case_index < len(workloads), "case index out of range")
        case = workloads[args.case_index]
        pair = run_compact_case(case)
        print(json.dumps({
            "input": pair["input"], "config": case.meta,
            "metrics": {k: {kk: vv for kk, vv in v.items()
                            if not kk.startswith("_")}
                        for k, v in pair["metrics"].items()},
            "starts": {k: v["starts"] for k, v in pair["results"].items()},
        }, ensure_ascii=False, indent=2, sort_keys=True))
        return 0

    started = datetime.now(timezone.utc)
    result = run_compact(args.seed_count, args.progress)
    if args.mode == "demo":
        _print_strict(strict1200["selected_cells"])
        _print_compact(result["cells"])
        print(json.dumps(checks, indent=2, sort_keys=True))
        return 0

    # Representative contrast: first compact case where budget differs from strict.
    contrast = None
    for r in result["rows"]:
        if r["policies"]["budget_l0.5"]["T"] != r["policies"]["strict"]["T"]:
            contrast = r
            break
    # Keep explicit admit/decline >gap controls as trace contrasts.
    control = run_compact_case(control_case(10, 12))
    decline = run_compact_case(control_case(10, 30))
    report = {
        "schema": "scheduling_prior_policies_blocking/v1",
        "generated_at": started.isoformat(),
        "command": _command(),
        "master_seed": MASTER,
        "strict_1200": strict1200,
        "compact_grid": {
            "n": N, "k_values": K_VALUES, "L_values": L_VALUES,
            "profiles": PROFILES, "seed_count": args.seed_count,
            "attempted": len(result["rows"]), "valid": len(result["rows"]),
            "invalid": 0, "elapsed_seconds": round(result["elapsed_seconds"], 3),
            "budget_defaults": BUDGET_DEFAULTS,
            "budget_lambdas": list(BUDGET_LAMBDAS),
        },
        "checks": checks,
        "compact_cells": result["cells"],
        "compact_per_case": [
            {"id": r["id"], "config": r["config"],
             "input": r["input"],
             "policies": {p: {kk: vv for kk, vv in m.items()
                              if not kk.startswith("_")}
                          for p, m in r["policies"].items()}}
            for r in result["rows"]],
        "representative_grid_case": contrast,
        "gap_controls": {
            "admit": {
                "input": control["input"],
                "metrics": {k: {kk: vv for kk, vv in v.items()
                                if not kk.startswith("_")}
                            for k, v in control["metrics"].items()},
                "starts": {k: control["results"][k]["starts"] for k in control["results"]},
                "fifo_trace": control["results"]["fifo"]["trace"],
                "strict_trace": control["results"]["strict"]["trace"],
                "budget_trace": control["results"]["budget_l0.5"]["trace"],
                "budget_plans": control["results"]["budget_l0.5"]["plans"],
            },
            "decline": {
                "input": decline["input"],
                "metrics": {k: {kk: vv for kk, vv in v.items()
                                if not kk.startswith("_")}
                            for k, v in decline["metrics"].items()},
                "starts": {k: decline["results"][k]["starts"] for k in decline["results"]},
                "fifo_trace": decline["results"]["fifo"]["trace"],
                "strict_trace": decline["results"]["strict"]["trace"],
                "budget_trace": decline["results"]["budget_l0.5"]["trace"],
                "budget_plans": decline["results"]["budget_l0.5"]["plans"],
            },
        },
        "n40_budget_note": "N=40 budget policy was not run: original MAX_WAITING=8 and factorial permutation search; missing-timeout workloads are outside its finite-timeout semantics.",
        "assumptions": [
            "Strict1200 part is read directly from the saved 1200-case report; original policy artifacts are untouched.",
            "Compact budget comparison uses N=6 all-known finite timeouts; original budget engine cannot represent None timeouts.",
            "Compact jobs all arrive at t=0; initial R uses 2 GPUs; actual=timeout for every job; latent durations are common across K/L.",
            "The budget engine enumerates all waiting permutations with earliest feasible placement; exactness is only within that limited candidate space.",
            "Changing N=40 to N=6 changes the sample; compact budget results are not a direct same-1200-case comparison.",
        ],
        "limitations": [
            "No missing-timeout budget claim; original budget model requires finite timeouts.",
            "No global optimum/Pareto claim for budget or strict policies.",
            "All-known actual=timeout removes early-completion and timeout-upper-bound confounds.",
            "Synthetic workload, not production representativeness.",
        ],
    }
    os.makedirs(os.path.dirname(args.output), exist_ok=True)
    with open(args.output, "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False, sort_keys=True)
        f.write("\n")
    _write_csv(args.csv, result["rows"])
    print(f"\nwrote {args.output}")
    print(f"wrote {args.csv}")
    print(f"strict1200 valid={strict1200['valid']} invalid={strict1200['invalid']}")
    print(f"compact attempted={len(result['rows'])} valid={len(result['rows'])} "
          f"invalid=0 elapsed={result['elapsed_seconds']:.2f}s")
    _print_strict(strict1200["selected_cells"])
    _print_compact(result["cells"])
    print("\nGap controls:")
    for label, ctl in (("admit", control), ("decline", decline)):
        print(f"  {label}:")
        for pol in ("fifo", "strict", "budget_l0.5"):
            m = ctl["metrics"][pol]
            print(f"    {pol:<12} T={m['T']} idle={m['idle']:.3f} "
                  f"starts={ctl['results'][pol]['starts']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
