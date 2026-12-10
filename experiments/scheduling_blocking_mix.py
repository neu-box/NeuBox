#!/usr/bin/env python3
"""Controlled workload-sensitivity study: 4-GPU frequency vs FIFO blocking.

New isolated experiment.  Reuses the existing FIFO, strict known-window,
adaptive trial (5 x 1.5 uncapped) and cap20 policies unchanged.  No budget
optimizer, no policy tuning.

All workloads: G=4, one initial R occupying exactly 2 GPUs, 40 submitted jobs
all arriving at t=0.  K jobs request 4 GPUs; the other slots use a fixed
underlying 1/2-GPU demand.  Latent durations, masks and order ranks are fixed
per seed and reused across K/L/panels.

Usage:
  python3 -B experiments/scheduling_blocking_mix.py [all|checks|run|demo]
  python3 -B experiments/scheduling_blocking_mix.py run --seed-count 10
  python3 -B experiments/scheduling_blocking_mix.py run --case-index 137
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

from scheduling_window import WCase, WRun, WSpec, Sim as StrictSim, _p95
from scheduling_trial_window import CAP, TrialSim

MASTER = 20261208
RESULT_DIR = os.path.join(os.path.dirname(__file__), "results")
K_VALUES = (1, 2, 4, 10, 20)
L_VALUES = (10, 60, 180)
PROFILES = ("head", "random")
R_MODES = ("known", "unknown")
MISSING_RATES = (0.0, 0.5)
N_JOBS = 40


class MixError(RuntimeError):
    pass


def _require(ok: bool, msg: str) -> None:
    if not ok:
        raise MixError(msg)


@dataclass(frozen=True)
class Latent:
    seed_index: int
    durations: tuple[int, ...]
    base_gpu: tuple[int, ...]
    mask_u: tuple[float, ...]
    ranks: tuple[int, ...]


def make_latent(seed_index: int) -> Latent:
    rng = random.Random(MASTER + seed_index * 1_000_003)
    durations = tuple(rng.randint(2, 12) for _ in range(N_JOBS))
    base = [1] * 20 + [2] * 20
    rng.shuffle(base)
    mask_u = tuple(rng.random() for _ in range(N_JOBS))
    ranks = list(range(N_JOBS))
    rng.shuffle(ranks)
    return Latent(seed_index, durations, tuple(base), mask_u, tuple(ranks))


def four_slots(latent: Latent, k: int, profile: str) -> set[int]:
    if profile == "head":
        chosen = {0}
        rest = sorted(range(1, N_JOBS), key=lambda i: latent.ranks[i])
        chosen.update(rest[:k - 1])
        return chosen
    return set(sorted(range(N_JOBS), key=lambda i: latent.ranks[i])[:k])


def make_case(latent: Latent, k: int, L: int, profile: str,
              r_mode: str, missing_rate: float) -> WCase:
    _require(k in K_VALUES, f"bad K {k}")
    _require(L in L_VALUES, f"bad L {L}")
    _require(profile in PROFILES, f"bad profile {profile}")
    _require(r_mode in R_MODES, f"bad R mode {r_mode}")
    _require(missing_rate in MISSING_RATES, f"bad missing rate {missing_rate}")
    chosen = four_slots(latent, k, profile)
    specs: list[WSpec] = []
    missing_ids: list[str] = []
    for i in range(N_JOBS):
        gpu = 4 if i in chosen else latent.base_gpu[i]
        dur = latent.durations[i]
        miss = missing_rate > 0 and latent.mask_u[i] < missing_rate
        timeout = None if miss else dur
        if miss:
            missing_ids.append(f"j{i}")
        specs.append(WSpec(f"j{i}", 0, gpu, timeout, dur, i))
    r_timeout = L if r_mode == "known" else None
    r = WRun("R", 2, r_timeout, L, 0)
    n1 = sum(1 for s in specs if s.gpu == 1)
    n2 = sum(1 for s in specs if s.gpu == 2)
    n4 = sum(1 for s in specs if s.gpu == 4)
    _require(n4 == k, f"K mismatch {n4} != {k}")
    _require(n1 + n2 + n4 == N_JOBS, "job count changed")
    return WCase(4, tuple(specs), (r,), {
        "k": k, "L": L, "profile": profile, "r_mode": r_mode,
        "missing_rate": missing_rate, "seed_index": latent.seed_index,
        "latent_seed": MASTER + latent.seed_index * 1_000_003,
        "missing_ids": missing_ids, "n1": n1, "n2": n2, "n4": n4,
    })


def workload_id(k: int, L: int, profile: str, r_mode: str,
                missing_rate: float, seed_index: int) -> str:
    return f"K{k}_L{L}_{profile}_{r_mode}_m{missing_rate:g}_s{seed_index}"


def build_workloads(k_values: tuple[int, ...], lengths: tuple[int, ...],
                    profiles: tuple[str, ...], r_modes: tuple[str, ...],
                    missing_rates: tuple[float, ...], seed_count: int) -> list[WCase]:
    latents = [make_latent(i) for i in range(seed_count)]
    out = []
    for k, L, profile, r_mode, miss in product(
            k_values, lengths, profiles, r_modes, missing_rates):
        for latent in latents:
            out.append(make_case(latent, k, L, profile, r_mode, miss))
    return out


def _duration_map(res: dict[str, Any]) -> dict[str, Optional[float]]:
    return {r["id"]: (None if r["start"] is None or r["finish"] is None
                      else r["finish"] - r["start"])
            for r in res["records"]}


def _timeout_map(res: dict[str, Any]) -> dict[str, bool]:
    return {r["id"]: r["timed_out"] for r in res["records"]}


def fifo_exposure(case: WCase, fifo: dict[str, Any]) -> dict[str, Any]:
    """Post-hoc FIFO sweep: 4-GPU head exposure, fitting candidates, tail idle."""
    seq = {s.id: s.seq for s in case.specs}
    recs = fifo["records"]
    events = sorted({0} | {r["start"] for r in recs if r["start"] is not None}
                    | {r["finish"] for r in recs if r["finish"] is not None})
    total_idle = 0.0
    tail_idle = 0.0
    head4_any_duration = 0.0
    head4_free_duration = 0.0
    head4_free_idle = 0.0
    head4_cand_duration = 0.0
    head4_cand_idle = 0.0
    head4_jobs: set[str] = set()
    head4_free_jobs: set[str] = set()
    head4_cand_jobs: set[str] = set()
    for a, b in zip(events, events[1:]):
        if b <= a:
            continue
        dt = b - a
        running = [r for r in recs
                   if r["start"] is not None and r["start"] <= a < (r["finish"] or math.inf)]
        waiting = [r for r in recs if not r["initial"] and r["start"] > a]
        free = case.cap - sum(r["gpu"] for r in running)
        _require(free >= 0, "negative free in exposure sweep")
        idle = free * dt
        total_idle += idle
        if not waiting:
            tail_idle += idle
            continue
        head = min(waiting, key=lambda r: seq.get(r["id"], 10**9))
        if head["gpu"] != 4:
            continue
        head4_jobs.add(head["id"])
        head4_any_duration += dt
        if free > 0:
            head4_free_jobs.add(head["id"])
            head4_free_duration += dt
            head4_free_idle += idle
            if any(w["id"] != head["id"] and w["gpu"] <= free for w in waiting):
                head4_cand_jobs.add(head["id"])
                head4_cand_duration += dt
                head4_cand_idle += idle
    expected = case.cap * fifo["T"] - fifo["busy"]
    _require(abs(total_idle - expected) < 1e-9,
             f"FIFO idle sweep {total_idle} != {expected}")
    return {
        "total_idle": total_idle,
        "tail_no_wait_idle": tail_idle,
        "head4_waiting_jobs": len(head4_jobs),
        "head4_any_blocked_duration": head4_any_duration,
        "head4_free_jobs": len(head4_free_jobs),
        "head4_free_duration": head4_free_duration,
        "head4_free_idle": head4_free_idle,
        "head4_candidate_jobs": len(head4_cand_jobs),
        "head4_candidate_duration": head4_cand_duration,
        "head4_candidate_idle": head4_cand_idle,
        "idle_fraction": total_idle / (case.cap * fifo["T"]),
    }


def policy_metrics(res: dict[str, Any], fifo: dict[str, Any]) -> dict[str, Any]:
    waits: dict[int, list[float]] = {1: [], 2: [], 4: []}
    extra4: list[float] = []
    fifo_starts = {r["id"]: r["start"] for r in fifo["records"]}
    for r in res["records"]:
        if r["initial"] or r["start"] is None:
            continue
        if r["gpu"] in waits:
            waits[r["gpu"]].append(r["start"] - r["arrival"])
        if r["gpu"] == 4:
            fs = fifo_starts.get(r["id"])
            extra4.append(max(0, r["start"] - fs) if fs is not None else 0)
    positive4 = [x for x in extra4 if x > 0]
    trial = res.get("trial") or {}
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
            "positive_n": len(positive4),
            "p95_positive": _p95(positive4),
        },
        "backfills": len(res["admissions"]),
        "growth_count": trial.get("growth_count", 0),
        "max_width": trial.get("max_width", 0.0),
        "drain_events": len(trial.get("drain_events", [])),
        "drain_delay_max": trial.get("drain_delay_max", 0.0),
        "speculative_admissions": trial.get("speculative_admissions", 0),
        "_waits": waits,
        "_extra4": extra4,
        "_result": res,
    }


def run_case(case: WCase) -> dict[str, Any]:
    fifo = StrictSim(case, "fifo").run().result()
    strict = StrictSim(case, "window").run().result()
    trial = TrialSim(case, None).run().result()
    cap = TrialSim(case, CAP).run().result()
    res = {"fifo": fifo, "strict": strict, "trial": trial, "trial_cap": cap}
    for name, r in res.items():
        _require(r["complete"], f"{name} incomplete")
        _require(r["busy"] == fifo["busy"],
                 f"{name} busy mismatch {r['busy']} vs {fifo['busy']}")
        _require(_duration_map(r) == _duration_map(fifo),
                 f"{name} duration mismatch")
        _require(_timeout_map(r) == _timeout_map(fifo),
                 f"{name} timeout mismatch")
    return {
        "results": res,
        "metrics": {name: policy_metrics(r, fifo) for name, r in res.items()},
        "exposure": fifo_exposure(case, fifo),
    }


def cell_key(case: WCase) -> tuple[int, int, str, str, float]:
    m = case.meta
    return (m["k"], m["L"], m["profile"], m["r_mode"], m["missing_rate"])


def summarize(rows: list[dict[str, Any]]) -> dict[str, Any]:
    if not rows:
        return {"n": 0}
    out: dict[str, Any] = {"n": len(rows)}
    fifo_T = [r["policies"]["fifo"]["T"] for r in rows]
    for pol in ("fifo", "strict", "trial", "trial_cap"):
        T = [r["policies"][pol]["T"] for r in rows]
        idle = [r["policies"][pol]["idle"] for r in rows]
        capT = sum(r["cap"] * r["policies"][pol]["T"] for r in rows)
        idleT = sum(r["cap"] * r["policies"][pol]["T"] -
                    r["policies"][pol]["busy"] for r in rows)
        waits = {g: [] for g in (1, 2, 4)}
        extra4 = []
        for r in rows:
            for g in waits:
                waits[g].extend(r["policies"][pol]["_waits"][g])
            extra4.extend(r["policies"][pol]["_extra4"])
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
            "wait_by_gpu": {
                str(g): {"n": len(v),
                         "mean": statistics.fmean(v) if v else None,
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
            "backfills": sum(r["policies"][pol]["backfills"] for r in rows),
            "growth_count": sum(r["policies"][pol]["growth_count"] for r in rows),
            "max_width": max((r["policies"][pol]["max_width"] for r in rows),
                             default=0.0),
            "drain_events": sum(r["policies"][pol]["drain_events"] for r in rows),
            "drain_delay_max": max((r["policies"][pol]["drain_delay_max"]
                                    for r in rows), default=0.0),
            "speculative_admissions": sum(
                r["policies"][pol]["speculative_admissions"] for r in rows),
        }
        out[pol]["regression_count"] = out[pol]["loss_vs_fifo"]
        out[pol]["regression_seeds"] = [
            r["config"]["seed_index"] for r in rows
            if r["policies"][pol]["T"] > r["policies"]["fifo"]["T"]]
    # FIFO exposure aggregates
    ex = {k: [] for k in rows[0]["exposure"]}
    for r in rows:
        for k, v in r["exposure"].items():
            ex[k].append(v)
    out["fifo_exposure"] = {
        k: (statistics.fmean(v) if v else None) for k, v in ex.items()
    }
    out["fifo_exposure"]["total_idle_sum"] = sum(ex["total_idle"])
    out["fifo_exposure"]["head4_free_idle_sum"] = sum(ex["head4_free_idle"])
    out["fifo_exposure"]["head4_candidate_idle_sum"] = sum(ex["head4_candidate_idle"])
    out["fifo_exposure"]["tail_idle_sum"] = sum(ex["tail_no_wait_idle"])
    out["remaining_gpu_counts"] = {
        "n1_mean": statistics.fmean(r["config"]["n1"] for r in rows),
        "n2_mean": statistics.fmean(r["config"]["n2"] for r in rows),
        "n4": rows[0]["config"]["n4"],
    }
    return out


def _row(case: WCase, pair: dict[str, Any]) -> dict[str, Any]:
    m = case.meta
    return {
        "status": "pass",
        "id": workload_id(m["k"], m["L"], m["profile"], m["r_mode"],
                          m["missing_rate"], m["seed_index"]),
        "config": {
            "k": m["k"], "L": m["L"], "profile": m["profile"],
            "r_mode": m["r_mode"], "missing_rate": m["missing_rate"],
            "seed_index": m["seed_index"], "latent_seed": m["latent_seed"],
            "n1": m["n1"], "n2": m["n2"], "n4": m["n4"],
            "missing_submitted": len(m["missing_ids"]),
        },
        "cap": case.cap,
        "policies": pair["metrics"],
        "exposure": pair["exposure"],
    }


def run_grid(workloads: list[WCase], progress: int) -> dict[str, Any]:
    rows = []
    t0 = time.perf_counter()
    for i, case in enumerate(workloads):
        try:
            pair = run_case(case)
            row = _row(case, pair)
        except Exception as exc:  # noqa: BLE001
            m = case.meta
            row = {
                "status": "invalid", "id": workload_id(
                    m["k"], m["L"], m["profile"], m["r_mode"],
                    m["missing_rate"], m["seed_index"]),
                "config": {"k": m["k"], "L": m["L"], "profile": m["profile"],
                           "r_mode": m["r_mode"],
                           "missing_rate": m["missing_rate"],
                           "seed_index": m["seed_index"]},
                "error": f"{type(exc).__name__}: {exc}",
                "traceback": traceback.format_exc(),
            }
        rows.append(row)
        done = i + 1
        if progress and (done % progress == 0 or done == len(workloads)):
            print(f"workloads {done}/{len(workloads)} "
                  f"elapsed={time.perf_counter()-t0:.1f}s", flush=True)
    valid = [r for r in rows if r.get("status") == "pass"]
    grouped: dict[tuple[int, int, str, str, float], list[dict[str, Any]]] = {}
    for r in valid:
        c = r["config"]
        grouped.setdefault((c["k"], c["L"], c["profile"], c["r_mode"],
                            c["missing_rate"]), []).append(r)
    cells = []
    for key in sorted(grouped, key=lambda x: (x[2], x[3], x[4], x[1], x[0])):
        k, L, profile, r_mode, miss = key
        cells.append({
            "k": k, "L": L, "profile": profile, "r_mode": r_mode,
            "missing_rate": miss,
            "summary": summarize(grouped[key]),
        })
    return {
        "rows": rows,
        "valid": valid,
        "cells": cells,
        "elapsed_seconds": time.perf_counter() - t0,
    }


def _manual(name: str, L: int, r_mode: str) -> WCase:
    specs = (WSpec("A", 0, 4, 10, 10, 0),
             WSpec("B", 0, 2, 100, 100, 1))
    r = WRun("R", 2, L if r_mode == "known" else None, L, 0)
    return WCase(4, specs, (r,), {"name": name})


def run_checks() -> dict[str, Any]:
    known = run_case(_manual("known", 100, "known"))
    unknown = run_case(_manual("unknown", 100, "unknown"))
    _require(known["results"]["fifo"]["T"] == 210, "known FIFO T")
    _require(known["results"]["strict"]["T"] == 110, "known strict T")
    _require(known["results"]["trial"]["T"] == 110, "known trial T")
    _require(unknown["results"]["fifo"]["T"] == 210, "unknown FIFO T")
    _require(unknown["results"]["strict"]["T"] == 210, "unknown strict T")
    _require(unknown["results"]["trial"]["T"] == 210, "unknown trial T")
    latent = make_latent(0)
    cases = {}
    for k in (1, 4, 20):
        for profile in PROFILES:
            cases[(k, profile)] = make_case(latent, k, 180, profile,
                                             "known", 0.5)
    _require(cases[(1, "head")].specs[0].gpu == 4,
             "targeted profile did not force head")
    _require(four_slots(latent, 4, "head") != four_slots(latent, 4, "random"),
             "targeted and random four-card selections unexpectedly identical")
    for k in (1, 4, 20):
        for profile in PROFILES:
            c = cases[(k, profile)]
            _require(sum(s.gpu == 4 for s in c.specs) == k, "K count")
            _require(all(s.arrival == 0 for s in c.specs), "arrival not 0")
            _require(c.initial_running[0].gpu == 2, "R not 2 GPUs")
    for i in range(N_JOBS):
        vals = {(cases[(k, p)].specs[i].actual,
                 cases[(k, p)].specs[i].timeout)
                for k in (1, 4, 20) for p in PROFILES}
        _require(len({v[0] for v in vals}) == 1, "actual duration resampled")
        _require(len({v[1] for v in vals}) == 1, "mask resampled")
    return {
        "known_control": {
            "fifo_T": known["results"]["fifo"]["T"],
            "strict_T": known["results"]["strict"]["T"],
            "trial_T": known["results"]["trial"]["T"],
        },
        "unknown_control": {
            "fifo_T": unknown["results"]["fifo"]["T"],
            "strict_T": unknown["results"]["strict"]["T"],
            "trial_T": unknown["results"]["trial"]["T"],
        },
        "forcing_and_coupling": {"targeted_head_4gpu": True,
                                 "k_counts_ok": True,
                                 "latent_actuals_and_masks_reused": True},
    }


def _flatten_cells(cells: list[dict[str, Any]]) -> dict[str, Any]:
    out = {}
    for c in cells:
        name = (f"{c['profile']}_R{c['r_mode']}_m{c['missing_rate']:g}_"
                f"K{c['k']}_L{c['L']}")
        out[name] = c["summary"]
    return out


def _print_key_tables(cells: list[dict[str, Any]]) -> None:
    print("\nTargeted head, L=180, known R:")
    for c in cells:
        if (c["profile"] == "head" and c["L"] == 180
                and c["r_mode"] == "known" and c["missing_rate"] == 0.0):
            s = c["summary"]
            print(f"  K={c['k']:<2} FIFO T={s['fifo']['T_mean']:.2f} "
                  f"trial T={s['trial']['T_mean']:.2f} "
                  f"({s['trial']['T_change_pct_vs_fifo']:+.2f}%) "
                  f"w/t/l={s['trial']['win_vs_fifo']}/{s['trial']['tie_vs_fifo']}/{s['trial']['loss_vs_fifo']} "
                  f"head4_free_idle={s['fifo_exposure']['head4_free_idle']:.1f} "
                  f"cand_idle={s['fifo_exposure']['head4_candidate_idle']:.1f}")
    print("\nTargeted head, L=180, unknown R:")
    for c in cells:
        if (c["profile"] == "head" and c["L"] == 180
                and c["r_mode"] == "unknown" and c["missing_rate"] == 0.0):
            s = c["summary"]
            print(f"  K={c['k']:<2} FIFO T={s['fifo']['T_mean']:.2f} "
                  f"trial T={s['trial']['T_mean']:.2f} "
                  f"({s['trial']['T_change_pct_vs_fifo']:+.2f}%) "
                  f"w/t/l={s['trial']['win_vs_fifo']}/{s['trial']['tie_vs_fifo']}/{s['trial']['loss_vs_fifo']} "
                  f"head4_free_idle={s['fifo_exposure']['head4_free_idle']:.1f} "
                  f"cand_idle={s['fifo_exposure']['head4_candidate_idle']:.1f}")


def _write_csv(path: str, rows: list[dict[str, Any]]) -> None:
    fields = ["id", "status", "k", "L", "profile", "r_mode", "missing_rate",
              "seed_index", "n1", "n2", "n4", "missing_submitted",
              "fifo_T", "strict_T", "trial_T", "trial_cap_T",
              "trial_T_minus_fifo", "trial_pct_vs_fifo",
              "fifo_idle", "strict_idle", "trial_idle", "trial_cap_idle",
              "fifo_head4_free_idle", "fifo_head4_candidate_idle",
              "fifo_total_idle", "fifo_tail_idle",
              "trial_extra4_max", "trial_extra4_positive_n",
              "trial_extra4_p95_all", "trial_extra4_p95_positive",
              "trial_backfills", "trial_growths", "trial_max_width",
              "trial_drain_max"]
    with open(path, "w", newline="", encoding="utf-8") as f:
        w = csv.DictWriter(f, fieldnames=fields)
        w.writeheader()
        for r in rows:
            if r.get("status") != "pass":
                w.writerow({"id": r["id"], "status": "invalid"})
                continue
            c = r["config"]
            p = r["policies"]
            e = r["exposure"]
            w.writerow({
                "id": r["id"], "status": r["status"], "k": c["k"],
                "L": c["L"], "profile": c["profile"], "r_mode": c["r_mode"],
                "missing_rate": c["missing_rate"], "seed_index": c["seed_index"],
                "n1": c["n1"], "n2": c["n2"], "n4": c["n4"],
                "missing_submitted": c["missing_submitted"],
                "fifo_T": p["fifo"]["T"], "strict_T": p["strict"]["T"],
                "trial_T": p["trial"]["T"],
                "trial_cap_T": p["trial_cap"]["T"],
                "trial_T_minus_fifo": p["trial"]["T"] - p["fifo"]["T"],
                "trial_pct_vs_fifo": (
                    (p["fifo"]["T"] - p["trial"]["T"]) / p["fifo"]["T"] * 100.0),
                "fifo_idle": p["fifo"]["idle"],
                "strict_idle": p["strict"]["idle"],
                "trial_idle": p["trial"]["idle"],
                "trial_cap_idle": p["trial_cap"]["idle"],
                "fifo_head4_free_idle": e["head4_free_idle"],
                "fifo_head4_candidate_idle": e["head4_candidate_idle"],
                "fifo_total_idle": e["total_idle"],
                "fifo_tail_idle": e["tail_no_wait_idle"],
                "trial_extra4_max": p["trial"]["extra_wait_4gpu"]["max"],
                "trial_extra4_positive_n": p["trial"]["extra_wait_4gpu"]["positive_n"],
                "trial_extra4_p95_all": p["trial"]["extra_wait_4gpu"]["p95_all_submitted"],
                "trial_extra4_p95_positive": p["trial"]["extra_wait_4gpu"]["p95_positive"],
                "trial_backfills": p["trial"]["backfills"],
                "trial_growths": p["trial"]["growth_count"],
                "trial_max_width": p["trial"]["max_width"],
                "trial_drain_max": p["trial"]["drain_delay_max"],
            })


def _command() -> str:
    flags = ["-B"] if sys.flags.dont_write_bytecode else []
    return " ".join([sys.executable] + flags + sys.argv)


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("mode", nargs="?", default="all",
                    choices=("all", "checks", "run", "demo"))
    ap.add_argument("--seed-count", type=int, default=10)
    ap.add_argument("--k-values", default="1,2,4,10,20")
    ap.add_argument("--lengths", default="10,60,180")
    ap.add_argument("--profiles", default="head,random")
    ap.add_argument("--r-modes", default="known,unknown")
    ap.add_argument("--missing-rates", default="0,0.5")
    ap.add_argument("--output", default=os.path.join(
        RESULT_DIR, "scheduling_blocking_mix.json"))
    ap.add_argument("--csv", default=os.path.join(
        RESULT_DIR, "scheduling_blocking_mix.csv"))
    ap.add_argument("--progress", type=int, default=100)
    ap.add_argument("--case-index", type=int, default=None)
    args = ap.parse_args(argv[1:])
    k_values = tuple(int(x) for x in args.k_values.split(","))
    lengths = tuple(int(x) for x in args.lengths.split(","))
    profiles = tuple(args.profiles.split(","))
    r_modes = tuple(args.r_modes.split(","))
    missing = tuple(float(x) for x in args.missing_rates.split(","))
    workloads = build_workloads(k_values, lengths, profiles, r_modes,
                                missing, args.seed_count)

    if args.case_index is not None:
        _require(0 <= args.case_index < len(workloads), "case index out of range")
        case = workloads[args.case_index]
        pair = run_case(case)
        print(json.dumps({
            "input": {"cap": case.cap,
                      "initial_running": [r.__dict__ for r in case.initial_running],
                      "specs": [s.__dict__ for s in case.specs]},
            "config": case.meta,
            "metrics": {k: {kk: vv for kk, vv in v.items()
                            if not kk.startswith("_")}
                        for k, v in pair["metrics"].items()},
            "exposure": pair["exposure"],
            "starts": {k: pair["results"][k]["starts"]
                       for k in ("fifo", "strict", "trial", "trial_cap")},
        }, ensure_ascii=False, indent=2, sort_keys=True))
        return 0

    checks = run_checks()
    if args.mode == "checks":
        print("all blocking-mix checks passed")
        print(json.dumps(checks, indent=2, sort_keys=True))
        return 0

    started = datetime.now(timezone.utc)
    result = run_grid(workloads, args.progress)
    if args.mode == "demo":
        _print_key_tables(result["cells"])
        print(json.dumps(checks, indent=2, sort_keys=True))
        return 0

    # A few representative full traces: best/worst targeted L180 cases.
    cand = [r for r in result["valid"]
            if r["config"]["profile"] == "head" and r["config"]["L"] == 180]
    cand.sort(key=lambda r: r["policies"]["trial"]["T"] -
              r["policies"]["fifo"]["T"])
    reps = []
    for r in (cand[:2] + cand[-2:]):
        case = next(w for w in workloads if w.meta["k"] == r["config"]["k"]
                    and w.meta["L"] == r["config"]["L"]
                    and w.meta["profile"] == r["config"]["profile"]
                    and w.meta["r_mode"] == r["config"]["r_mode"]
                    and w.meta["missing_rate"] == r["config"]["missing_rate"]
                    and w.meta["seed_index"] == r["config"]["seed_index"])
        reps.append({
            "id": r["id"], "config": r["config"],
            "input": {"cap": case.cap,
                      "initial_running": [x.__dict__ for x in case.initial_running],
                      "specs": [x.__dict__ for x in case.specs]},
            "metrics": {k: {kk: vv for kk, vv in v.items()
                            if not kk.startswith("_")}
                        for k, v in r["policies"].items()},
            "exposure": r["exposure"],
            "fifo_trace": StrictSim(case, "fifo").run().result()["trace"],
            "trial_trace": TrialSim(case, None).run().result()["trace"],
        })
    report = {
        "schema": "scheduling_blocking_mix/v1",
        "generated_at": started.isoformat(),
        "command": _command(),
        "master_seed": MASTER,
        "seed_count": args.seed_count,
        "grid": {"k_values": k_values, "lengths": lengths,
                 "profiles": profiles, "r_modes": r_modes,
                 "missing_rates": missing},
        "attempted": len(workloads),
        "valid": len(result["valid"]),
        "invalid": len(workloads) - len(result["valid"]),
        "elapsed_seconds": round(result["elapsed_seconds"], 3),
        "checks": checks,
        "assumptions": [
            "All 40 submitted jobs arrive at t=0; saturated batch.",
            "Initial R uses exactly 2 GPUs and finishes naturally at L in both known/unknown panels.",
            "Submitted non-missing timeout equals latent duration; missing timeout=None, actual same latent duration. No early/late completion confound.",
            "Latent durations, masks and order ranks are fixed per seed and reused across K/L/panels.",
            "Changing K changes total GPU-card-time across K; policies within a case perform identical work.",
        ],
        "cells": result["cells"],
        "representative_cases": reps,
        "per_case": (
            [{k: v for k, v in r.items()
              if k not in ("policies", "exposure")} |
             {"policies": {p: {kk: vv for kk, vv in m.items()
                               if not kk.startswith("_")}
                           for p, m in r["policies"].items()},
              "exposure": r["exposure"]}
             if r.get("status") == "pass" else r
             for r in result["rows"]]),
        "limitations": [
            "Targeted-head profile is conditioned and not a general random workload.",
            "Changing K changes total work; do not compare absolute T across K as a pure scheduling effect.",
            "Synthetic idealized actual=timeout for known jobs; no production representativeness.",
            "No global optimality/Pareto claim.",
        ],
    }
    os.makedirs(os.path.dirname(args.output), exist_ok=True)
    with open(args.output, "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False, sort_keys=True)
        f.write("\n")
    _write_csv(args.csv, result["valid"])
    print(f"\nwrote {args.output}")
    print(f"wrote {args.csv}")
    print(f"workloads={len(workloads)} valid={len(result['valid'])} "
          f"invalid={len(workloads)-len(result['valid'])} "
          f"elapsed={result['elapsed_seconds']:.1f}s")
    _print_key_tables(result["cells"])
    return 0 if report["invalid"] == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
