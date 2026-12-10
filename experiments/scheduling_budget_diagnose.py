#!/usr/bin/env python3
"""Diagnose why budget-vs-FIFO gains are small on the fixed 1000 cases.

Read-only w.r.t. existing experiment sources and results.  This script imports
the existing generator, independent strict-FIFO simulator, and budget policy,
then:
  * post-hoc sweeps realized FIFO intervals for idle opportunities;
  * runs matched diagnostic ablations (original, lambda=0, lambda=0+generous D);
  * verifies two deterministic control cases.

Artifact: experiments/results/scheduling_budget_diagnosis.json
Usage:
  python3 -B experiments/scheduling_budget_diagnose.py \
    --count 1000 --seed 20261207 \
    --output experiments/results/scheduling_budget_diagnosis.json
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
import argparse
import json
import os
import statistics
import sys
import time
import traceback
from types import SimpleNamespace
from typing import Any, Optional

from scheduling_budget import RunningSpec, Sim, Spec
from scheduling_budget_compare import (
    Rec, Realized, check_realized, fifo_schedule,
)
from scheduling_budget_stress import MASTER_SEED, make_case

EPS = 1e-9
RESULT_DIR = os.path.join(os.path.dirname(__file__), "results")
COMPARE_REPORT = os.path.join(RESULT_DIR, "scheduling_budget_vs_fifo_1000.json")

CATEGORIES = (
    "no_queued_or_tail",
    "blocked_head_no_fitting_candidate",
    "blocked_head_with_fitting_candidate",
    "head_fit_unexpected",
)


class DiagnosisError(RuntimeError):
    pass


def _require(ok: bool, msg: str) -> None:
    if not ok:
        raise DiagnosisError(msg)


def _metrics(cap: int, recs: list[Rec]) -> tuple[int, int, float]:
    T = max(r.finish for r in recs)
    busy = sum(r.gpu * (r.finish - r.start) for r in recs)
    return T, busy, 1.0 - busy / (cap * T)


def _run_budget_specs(cap: int, specs: tuple[Spec, ...],
                      initial_running: tuple[RunningSpec, ...],
                      D1: float, beta: float, Dmax: float,
                      lam: float) -> tuple[Realized, dict[str, tuple[int, float]]]:
    sim = Sim(cap, specs, initial_running=initial_running,
              D1=D1, beta=beta, Dmax=Dmax, lam=lam).run()
    recs = [Rec(j.id, j.arrival, j.gpu, j.timeout, j.actual,
                j.start if j.start is not None else 0,
                j.finish if j.finish is not None else 0)
            for j in sim.jobs.values()]
    T, busy, idle = _metrics(cap, recs)
    real = Realized("budget", recs, T, busy, idle, sim.trace, [], len(sim.plans))
    anchors = {j.id: (j.b, j.L) for j in sim.jobs.values() if j.b is not None}
    return real, anchors


def _duration_map(real: Realized) -> dict[str, int]:
    return {r.id: r.finish - r.start for r in real.recs}


def _timeout_flags(real: Realized) -> dict[str, bool]:
    return {r.id: r.actual > r.timeout for r in real.recs}


def _validate_scenario(real: Realized, fifo: Realized, case: Any) -> None:
    check_realized(real, case, require_fifo_order=False)
    _require(real.busy == fifo.busy,
             f"busy mismatch {real.busy} vs {fifo.busy}")
    _require(_duration_map(real) == _duration_map(fifo),
             "per-job duration mismatch")
    _require(_timeout_flags(real) == _timeout_flags(fifo),
             "timeout outcome mismatch")


def _max_subset_fit(gpus: list[int], free: int) -> int:
    if free <= 0:
        return 0
    bits = 1
    for g in gpus:
        if g <= free:
            bits |= bits << g
    bits &= (1 << (free + 1)) - 1
    return bits.bit_length() - 1


def _empty_cat() -> dict[str, Any]:
    return {"intervals": 0, "duration": 0, "idle_card_time": 0,
            "instant_fit_bound_card_time": 0, "cases": set()}


def analyze_fifo_opportunity(case: Any, fifo: Realized) -> dict[str, Any]:
    """Independent post-hoc sweep of FIFO realized intervals.  Hindsight only."""
    seq = {sp.id: i for i, sp in enumerate(case.specs)}
    recs = fifo.recs
    events = sorted({0} | {r.arrival for r in recs} |
                    {r.start for r in recs} | {r.finish for r in recs})
    cats = {k: _empty_cat() for k in CATEGORIES}
    head4 = _empty_cat()
    head4_with_candidate = _empty_cat()
    total_idle = 0
    blocked_head_duration = 0
    blocked_head_zero_free_duration = 0

    for a, b in zip(events, events[1:]):
        if b <= a:
            continue
        dt = b - a
        running = [r for r in recs if r.start <= a < r.finish]
        waiting = [r for r in recs if r.arrival <= a < r.start]
        free = case.cap - sum(r.gpu for r in running)
        _require(free >= 0, f"negative free at t={a}")
        idle = free * dt
        total_idle += idle
        if not waiting:
            cat = "no_queued_or_tail"
        else:
            head = min(waiting, key=lambda r: (r.arrival, seq.get(r.id, 10**9)))
            if head.gpu <= free:
                cat = "head_fit_unexpected"
            elif any(w.id != head.id and w.gpu <= free for w in waiting):
                cat = "blocked_head_with_fitting_candidate"
            else:
                cat = "blocked_head_no_fitting_candidate"
            if head.gpu > free:
                blocked_head_duration += dt
                if free == 0:
                    blocked_head_zero_free_duration += dt
        if idle <= 0:
            continue
        instant = _max_subset_fit([w.gpu for w in waiting], free) * dt
        c = cats[cat]
        c["intervals"] += 1
        c["duration"] += dt
        c["idle_card_time"] += idle
        c["instant_fit_bound_card_time"] += instant
        c["cases"].add(case.index)

        if waiting:
            head = min(waiting, key=lambda r: (r.arrival, seq.get(r.id, 10**9)))
            if head.gpu == 4 and free > 0:
                for target in (head4,):
                    target["intervals"] += 1
                    target["duration"] += dt
                    target["idle_card_time"] += idle
                    target["instant_fit_bound_card_time"] += instant
                    target["cases"].add(case.index)
                if any(w.id != head.id and w.gpu <= free for w in waiting):
                    for target in (head4_with_candidate,):
                        target["intervals"] += 1
                        target["duration"] += dt
                        target["idle_card_time"] += idle
                        target["instant_fit_bound_card_time"] += instant
                        target["cases"].add(case.index)

    expected = case.cap * fifo.T - fifo.busy
    _require(abs(total_idle - expected) < EPS,
             f"idle sweep {total_idle} != {expected}")
    return {
        "total_idle": total_idle,
        "capacity_time": case.cap * fifo.T,
        "blocked_head_duration": blocked_head_duration,
        "blocked_head_zero_free_duration": blocked_head_zero_free_duration,
        "categories": cats,
        "head4g_free": head4,
        "head4g_free_with_candidate": head4_with_candidate,
    }


def _merge_cat(dst: dict[str, Any], src: dict[str, Any]) -> None:
    for k in ("intervals", "duration", "idle_card_time",
              "instant_fit_bound_card_time"):
        dst[k] += src[k]
    dst["cases"].update(src["cases"])


def _finish_cat(c: dict[str, Any], total_idle: int,
                total_capacity: Optional[int] = None) -> dict[str, Any]:
    idle = c["idle_card_time"]
    bound = c["instant_fit_bound_card_time"]
    out = {
        "intervals": c["intervals"],
        "duration": c["duration"],
        "idle_card_time": idle,
        "share_of_total_idle": idle / total_idle if total_idle else 0.0,
        "instant_fit_bound_card_time": bound,
        "instant_fit_bound_share_of_category_idle":
            bound / idle if idle else 0.0,
        "cases": len(c["cases"]),
    }
    if total_capacity:
        out["idle_pp_of_total_capacity"] = idle / total_capacity * 100.0
        out["instant_fit_bound_pp_of_total_capacity"] = (
            bound / total_capacity * 100.0)
    return out


def aggregate_opportunity(per_case: list[dict[str, Any]],
                          use_case: Any) -> dict[str, Any]:
    chosen = [x for x in per_case if use_case(x["case"])]
    total_idle = sum(x["opp"]["total_idle"] for x in chosen)
    capacity = sum(x["opp"]["capacity_time"] for x in chosen)
    cats = {k: _empty_cat() for k in CATEGORIES}
    head4 = _empty_cat()
    head4c = _empty_cat()
    blocked_duration = blocked_zero = 0
    for x in chosen:
        for k in CATEGORIES:
            _merge_cat(cats[k], x["opp"]["categories"][k])
        _merge_cat(head4, x["opp"]["head4g_free"])
        _merge_cat(head4c, x["opp"]["head4g_free_with_candidate"])
        blocked_duration += x["opp"]["blocked_head_duration"]
        blocked_zero += x["opp"]["blocked_head_zero_free_duration"]
    cat_out = {k: _finish_cat(v, total_idle, capacity) for k, v in cats.items()}
    blocked_idle = (cats["blocked_head_no_fitting_candidate"]["idle_card_time"] +
                    cats["blocked_head_with_fitting_candidate"]["idle_card_time"])
    blocked_intervals = (cats["blocked_head_no_fitting_candidate"]["intervals"] +
                         cats["blocked_head_with_fitting_candidate"]["intervals"])
    fit_cat = cat_out["blocked_head_with_fitting_candidate"]
    h4 = _finish_cat(head4, total_idle, capacity)
    h4c = _finish_cat(head4c, total_idle, capacity)
    h4["with_fitting_candidate"] = h4c
    h4["with_fitting_candidate_share_of_head4_idle"] = (
        h4c["idle_card_time"] / h4["idle_card_time"] if h4["idle_card_time"] else 0.0)
    return {
        "cases": len(chosen),
        "total_capacity_card_time": capacity,
        "total_idle_card_time": total_idle,
        "idle_fraction_pooled": total_idle / capacity if capacity else 0.0,
        "categories": cat_out,
        "blocked_head_total": {
            "intervals": blocked_intervals,
            "idle_card_time": blocked_idle,
            "share_of_total_idle": blocked_idle / total_idle if total_idle else 0.0,
            "with_fitting_candidate_intervals": fit_cat["intervals"],
            "with_fitting_candidate_idle_card_time": fit_cat["idle_card_time"],
            "with_fitting_candidate_share_of_blocked_head_idle":
                fit_cat["idle_card_time"] / blocked_idle if blocked_idle else 0.0,
            "with_fitting_candidate_cases": fit_cat["cases"],
        },
        "blocked_head_duration": blocked_duration,
        "blocked_head_zero_free_duration": blocked_zero,
        "head4g_free": h4,
        "all_idle_instant_fit_bound_card_time": sum(
            v["instant_fit_bound_card_time"] for v in cats.values()),
        "all_idle_instant_fit_bound_share": (
            sum(v["instant_fit_bound_card_time"] for v in cats.values()) /
            total_idle if total_idle else 0.0),
        "all_idle_instant_fit_bound_pp_of_capacity": (
            sum(v["instant_fit_bound_card_time"] for v in cats.values()) /
            capacity * 100.0 if capacity else 0.0),
    }


def composition(cases: list[Any], rows: list[dict[str, Any]]) -> dict[str, Any]:
    def bump(d: dict[Any, int], k: Any) -> None:
        d[k] = d.get(k, 0) + 1

    out: dict[str, dict[Any, int]] = {
        "cap": {}, "pending_n": {}, "arrival_mode": {}, "initial_kind": {},
        "initial_used": {}, "budget_kind": {}, "lambda": {}, "actual_mode": {},
        "gpu_request": {}, "timeout_class": {},
        "actual_vs_timeout": {}, "cases_any_actual_gt_timeout": {},
        "empty_initial": {}, "saturated_initial": {},
        "fragmented_initial": {}, "has_4gpu_request": {},
    }
    jobs = actual_lt = actual_eq = actual_gt = 0
    for case in cases:
        bump(out["cap"], case.cap)
        bump(out["pending_n"], len(case.specs))
        bump(out["arrival_mode"], case.tags["arrival_mode"])
        bump(out["initial_kind"], case.tags["initial_kind"])
        bump(out["initial_used"], case.tags["initial_used"])
        bump(out["budget_kind"], case.tags["budget_kind"])
        bump(out["lambda"], f"{case.lam:g}")
        bump(out["actual_mode"], case.tags["actual_mode"])
        bump(out["empty_initial"], case.tags["empty_initial"])
        bump(out["saturated_initial"], case.tags["saturated_initial"])
        bump(out["fragmented_initial"], case.tags["fragmented_initial"])
        bump(out["has_4gpu_request"], any(sp.gpu == 4 for sp in case.specs))
        for tc in case.tags["timeout_classes"]:
            bump(out["timeout_class"], tc)
        any_gt = False
        for sp in case.specs:
            bump(out["gpu_request"], sp.gpu)
            actual = sp.actual if sp.actual is not None else sp.timeout
            jobs += 1
            if actual < sp.timeout:
                actual_lt += 1
            elif actual == sp.timeout:
                actual_eq += 1
            else:
                actual_gt += 1
                any_gt = True
        for rs in case.initial_running:
            actual = rs.actual if rs.actual is not None else rs.timeout
            jobs += 1
            if actual < rs.timeout:
                actual_lt += 1
            elif actual == rs.timeout:
                actual_eq += 1
            else:
                actual_gt += 1
                any_gt = True
        bump(out["cases_any_actual_gt_timeout"], any_gt)
    idle = [r["fifo_idle"] for r in rows]
    out["actual_vs_timeout"] = {"actual_lt_timeout": actual_lt,
                               "actual_eq_timeout": actual_eq,
                               "actual_gt_timeout": actual_gt,
                               "jobs": jobs}
    out["fifo_idle_fraction_stats"] = {
        "mean": statistics.fmean(idle),
        "median": statistics.median(idle),
        "p90": sorted(idle)[int(0.9 * (len(idle) - 1))],
        "max": max(idle),
    }
    out["job_counts"] = {
        "pending": sum(len(c.specs) for c in cases),
        "initial_running": sum(len(c.initial_running) for c in cases),
    }
    return {k: dict(sorted(v.items(), key=lambda kv: str(kv[0])))
            for k, v in out.items()}


def scenario_summary(rows: list[dict[str, Any]], key: str,
                     original_key: Optional[str] = None) -> dict[str, Any]:
    fifo_T = [r["fifo_T"] for r in rows]
    T = [r[key + "_T"] for r in rows]
    fifo_idle = [r["fifo_idle"] for r in rows]
    idle = [r[key + "_idle"] for r in rows]
    fifo_sum = sum(fifo_T)
    T_sum = sum(T)
    fifo_cap = sum(r["cap"] * r["fifo_T"] for r in rows)
    cap = sum(r["cap"] * r[key + "_T"] for r in rows)
    fifo_idle_time = sum(r["cap"] * r["fifo_T"] - r["busy"] for r in rows)
    idle_time = sum(r["cap"] * r[key + "_T"] - r["busy"] for r in rows)
    fifo_mean = statistics.fmean(fifo_idle)
    mean = statistics.fmean(idle)
    fifo_pooled = fifo_idle_time / fifo_cap
    pooled = idle_time / cap
    regressions = [r["index"] for r in rows if r[key + "_T"] > r["fifo_T"]]
    out = {
        "n": len(rows),
        "T_sum": T_sum,
        "T_mean": statistics.fmean(T),
        "T_reduction_pct_of_fifo_sum": (fifo_sum - T_sum) / fifo_sum * 100.0,
        "median_per_case_T_reduction_pct": statistics.median(
            (f - t) / f * 100.0 for f, t in zip(fifo_T, T)),
        "budget_shorter_win": sum(t < f for f, t in zip(fifo_T, T)),
        "tie": sum(t == f for f, t in zip(fifo_T, T)),
        "budget_longer_loss": sum(t > f for f, t in zip(fifo_T, T)),
        "regression_indices": regressions,
        "idle_fraction_mean": mean,
        "idle_fraction_pooled": pooled,
        "idle_pp_diff_mean_budget_minus_fifo": (mean - fifo_mean) * 100.0,
        "idle_pp_diff_pooled_budget_minus_fifo": (pooled - fifo_pooled) * 100.0,
    }
    if original_key is not None:
        orig_T = [r[original_key + "_T"] for r in rows]
        out["changed_T_vs_original"] = sum(a != b for a, b in zip(T, orig_T))
        out["shorter_T_vs_original"] = sum(a < b for a, b in zip(T, orig_T))
        out["longer_T_vs_original"] = sum(a > b for a, b in zip(T, orig_T))
    return out


def _print_scenario_table(summaries: dict[str, Any]) -> None:
    print(f"{'scenario':<24}{'Tsum':>8}{'Tmean':>8}{'Tred%':>8}"
          f"{'win/tie/loss':>15}{'idle mean':>10}{'idle pool':>10}{'pp(B-F)':>9}")
    for name, s in summaries.items():
        print(f"{name:<24}{s['T_sum']:>8}{s['T_mean']:>8.2f}"
              f"{s['T_reduction_pct_of_fifo_sum']:>8.2f}"
              f"{s['budget_shorter_win']:>7}/{s['tie']:<3}/{s['budget_longer_loss']:<3}"
              f"{s['idle_fraction_mean']*100:>9.2f}%"
              f"{s['idle_fraction_pooled']*100:>9.2f}%"
              f"{s['idle_pp_diff_pooled_budget_minus_fifo']:>+9.2f}")


def run_opportunity_and_ablations(count: int, seed: int,
                                  progress: int) -> dict[str, Any]:
    saved = None
    if os.path.exists(COMPARE_REPORT):
        saved = {c["index"]: c for c in json.load(open(COMPARE_REPORT))["per_case"]}
    cases = []
    rows = []
    opp_rows = []
    saved_fifo_mismatches = []
    saved_original_mismatches = []
    anchor_changes = {
        "lambda0": {"b": 0, "L": 0, "cases": 0},
        "lambda0_generous": {"b": 0, "L": 0, "cases": 0},
    }
    t0 = time.perf_counter()
    for i in range(count):
        case = make_case(i, seed)
        cases.append(case)
        try:
            fifo = fifo_schedule(case.cap, case.specs, case.initial_running)
            check_realized(fifo, case, require_fifo_order=True)
            opp = analyze_fifo_opportunity(case, fifo)
            original, orig_anchors = _run_budget_specs(
                case.cap, case.specs, case.initial_running,
                case.D1, case.beta, case.Dmax, case.lam)
            _validate_scenario(original, fifo, case)
            l0, l0_anchors = _run_budget_specs(
                case.cap, case.specs, case.initial_running,
                case.D1, case.beta, case.Dmax, 0.0)
            _validate_scenario(l0, fifo, case)
            gen, gen_anchors = _run_budget_specs(
                case.cap, case.specs, case.initial_running,
                1_000_000.0, case.beta, 1_000_000.0, 0.0)
            _validate_scenario(gen, fifo, case)
            for name, alt in (("lambda0", l0_anchors),
                              ("lambda0_generous", gen_anchors)):
                bs = any(orig_anchors.get(jid, (None, None))[0] != alt.get(jid, (None, None))[0]
                         for jid in set(orig_anchors) | set(alt))
                ls = any(orig_anchors.get(jid, (None, None))[1] != alt.get(jid, (None, None))[1]
                         for jid in set(orig_anchors) | set(alt))
                anchor_changes[name]["b"] += int(bs)
                anchor_changes[name]["L"] += int(ls)
                anchor_changes[name]["cases"] += int(bs or ls)
            if saved is not None and i in saved:
                sc = saved[i]
                if sc["fifo_T"] != fifo.T or abs(sc["fifo_idle"] - fifo.idle) > EPS:
                    saved_fifo_mismatches.append(i)
                if (sc["budget_T"] != original.T or
                        abs(sc["budget_idle"] - original.idle) > EPS):
                    saved_original_mismatches.append(i)
            rows.append({
                "index": i, "seed": case.seed, "cap": case.cap,
                "busy": fifo.busy,
                "fifo_T": fifo.T, "fifo_idle": fifo.idle,
                "original_T": original.T, "original_idle": original.idle,
                "lambda0_T": l0.T, "lambda0_idle": l0.idle,
                "lambda0_generous_T": gen.T,
                "lambda0_generous_idle": gen.idle,
            })
            opp_rows.append({"case": case, "opp": opp})
        except Exception as exc:  # noqa: BLE001 - account for every case
            rows.append({
                "index": i, "seed": case.seed, "cap": case.cap,
                "status": "invalid",
                "error": f"{type(exc).__name__}: {exc}",
                "traceback": traceback.format_exc(),
            })
        done = i + 1
        if progress and (done % progress == 0 or done == count):
            print(f"diagnosis cases {done}/{count} elapsed={time.perf_counter()-t0:.1f}s",
                  flush=True)
    valid = [r for r in rows if r.get("status") != "invalid"]
    summaries = {
        "original": scenario_summary(valid, "original"),
        "lambda0": scenario_summary(valid, "lambda0", "original"),
        "lambda0_generous": scenario_summary(valid, "lambda0_generous", "original"),
    }
    attribution = {
        "original_T_reduction_pct": summaries["original"]["T_reduction_pct_of_fifo_sum"],
        "lambda0_T_reduction_pct": summaries["lambda0"]["T_reduction_pct_of_fifo_sum"],
        "lambda0_generous_T_reduction_pct":
            summaries["lambda0_generous"]["T_reduction_pct_of_fifo_sum"],
        "soft_delay_cost_removed_T_gain_pp":
            summaries["lambda0"]["T_reduction_pct_of_fifo_sum"] -
            summaries["original"]["T_reduction_pct_of_fifo_sum"],
        "hard_budget_removed_T_gain_pp":
            summaries["lambda0_generous"]["T_reduction_pct_of_fifo_sum"] -
            summaries["lambda0"]["T_reduction_pct_of_fifo_sum"],
        "residual_after_lambda0_generous_T_reduction_pct":
            summaries["lambda0_generous"]["T_reduction_pct_of_fifo_sum"],
        "original_idle_pp": summaries["original"][
            "idle_pp_diff_pooled_budget_minus_fifo"],
        "lambda0_idle_pp": summaries["lambda0"][
            "idle_pp_diff_pooled_budget_minus_fifo"],
        "lambda0_generous_idle_pp": summaries["lambda0_generous"][
            "idle_pp_diff_pooled_budget_minus_fifo"],
    }
    return {
        "rows": rows,
        "valid": valid,
        "summaries": summaries,
        "attribution": attribution,
        "anchor_changes": anchor_changes,
        "saved_fifo_mismatches": saved_fifo_mismatches,
        "saved_original_mismatches": saved_original_mismatches,
        "composition": composition(cases, valid),
        "opportunity": {
            "all_cases": aggregate_opportunity(opp_rows, lambda x: True),
            "cap4_nodes": aggregate_opportunity(opp_rows, lambda x: x.cap == 4),
            "top_head4g_cases": sorted(
                [{"index": x["case"].index, "seed": x["case"].seed,
                  "cap": x["case"].cap,
                  "head4g_idle": x["opp"]["head4g_free"]["idle_card_time"],
                  "total_idle": x["opp"]["total_idle"],
                  "share": (x["opp"]["head4g_free"]["idle_card_time"] /
                            x["opp"]["total_idle"] if x["opp"]["total_idle"] else 0.0)}
                 for x in opp_rows if x["opp"]["head4g_free"]["idle_card_time"] > 0],
                key=lambda z: z["head4g_idle"], reverse=True)[:10],
        },
        "elapsed_seconds": time.perf_counter() - t0,
    }


def run_controls() -> dict[str, Any]:
    # Control A: 4-GPU head blocks; B fits the 2 free GPUs and can be reordered.
    specs_a = (Spec("A", 0, 4, 10, 10), Spec("B", 0, 2, 100, 100))
    run_a = (RunningSpec("R", 2, 100, 100, 0),)
    case_a = SimpleNamespace(cap=4, specs=specs_a, initial_running=run_a)
    fifo_a = fifo_schedule(4, specs_a, run_a)
    check_realized(fifo_a, case_a, require_fifo_order=True)
    budget_a, _ = _run_budget_specs(4, specs_a, run_a, 5.0, 0.5, 10.0, 0.5)
    _validate_scenario(budget_a, fifo_a, case_a)
    fa = {r.id: r for r in fifo_a.recs}
    ba = {r.id: r for r in budget_a.recs}
    _require(fifo_a.T == 210 and fifo_a.busy == 440, "control A FIFO values")
    _require(abs(fifo_a.idle - 400 / 840) < EPS, "control A FIFO idle")
    _require((fa["A"].start, fa["B"].start) == (100, 110), "control A FIFO starts")
    _require(budget_a.T == 110 and budget_a.busy == 440, "control A budget values")
    _require(abs(budget_a.idle) < EPS, "control A budget idle")
    _require((ba["B"].start, ba["A"].start) == (0, 100), "control A budget starts")

    # Control B: filling B into an earlier hole improves B's wait but not T/idle.
    specs_b = (Spec("A", 0, 4, 10, 10), Spec("B", 0, 1, 5, 5),
               Spec("C", 0, 1, 100, 100))
    run_b = (RunningSpec("R", 2, 10, 10, 0),)
    case_b = SimpleNamespace(cap=4, specs=specs_b, initial_running=run_b)
    fifo_b = fifo_schedule(4, specs_b, run_b)
    check_realized(fifo_b, case_b, require_fifo_order=True)
    budget_b, _ = _run_budget_specs(4, specs_b, run_b, 5.0, 0.5, 10.0, 0.5)
    _validate_scenario(budget_b, fifo_b, case_b)
    fb = {r.id: r for r in fifo_b.recs}
    bb = {r.id: r for r in budget_b.recs}
    _require(fifo_b.T == 120 and fifo_b.busy == 165, "control B FIFO values")
    _require(abs(fifo_b.idle - 315 / 480) < EPS, "control B FIFO idle")
    _require((fb["A"].start, fb["B"].start, fb["C"].start) == (10, 20, 20),
             "control B FIFO starts")
    _require(budget_b.T == 120 and budget_b.busy == 165, "control B budget values")
    _require(abs(budget_b.idle - 315 / 480) < EPS, "control B budget idle")
    # Hypothetical hole-filling schedule: B 0..5, A 10..20, C 20..120.
    hypothetical = [
        Rec("R", 0, 2, 10, 10, 0, 10),
        Rec("B", 0, 1, 5, 5, 0, 5),
        Rec("A", 0, 4, 10, 10, 10, 20),
        Rec("C", 0, 1, 100, 100, 20, 120),
    ]
    hT, hbusy, hidle = _metrics(4, hypothetical)
    _require(hT == 120 and hbusy == 165 and abs(hidle - 315 / 480) < EPS,
             "control B hypothetical metrics")
    return {
        "A_head_4gpu_blocked": {
            "fifo": {"T": fifo_a.T, "busy": fifo_a.busy, "idle": fifo_a.idle,
                     "starts": {r.id: r.start for r in fifo_a.recs}},
            "budget": {"T": budget_a.T, "busy": budget_a.busy,
                       "idle": budget_a.idle,
                       "starts": {r.id: r.start for r in budget_a.recs}},
            "checks": "FIFO T=210 busy=440 idle=47.619%; budget T=110 idle=0; B=0, A=100",
        },
        "B_hole_fill_not_global": {
            "fifo": {"T": fifo_b.T, "busy": fifo_b.busy, "idle": fifo_b.idle,
                     "starts": {r.id: r.start for r in fifo_b.recs}},
            "budget": {"T": budget_b.T, "busy": budget_b.busy,
                       "idle": budget_b.idle,
                       "starts": {r.id: r.start for r in budget_b.recs}},
            "hypothetical_B_early": {
                "T": hT, "busy": hbusy, "idle": hidle,
                "starts": {"R": 0, "B": 0, "A": 10, "C": 20},
                "B_wait": 0,
            },
            "budget_filled_B_early": bb["B"].start == 0,
            "same_T_as_hypothetical": budget_b.T == hT,
            "checks": "FIFO and budget T=120 busy=165 idle=65.625%; B wait is local only",
        },
    }


def _command() -> str:
    flags = ["-B"] if sys.flags.dont_write_bytecode else []
    return " ".join([sys.executable] + flags + sys.argv)


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--count", type=int, default=1000)
    ap.add_argument("--seed", type=int, default=MASTER_SEED)
    ap.add_argument("--output", default=os.path.join(
        RESULT_DIR, "scheduling_budget_diagnosis.json"))
    ap.add_argument("--progress", type=int, default=100)
    args = ap.parse_args(argv[1:])
    if args.count <= 0:
        print("--count must be positive", file=sys.stderr)
        return 2
    started = datetime.now(timezone.utc)
    controls = run_controls()
    print("ok - control A: head 4-GPU block, FIFO T=210 idle=47.619%, "
          "budget T=110 idle=0")
    print("ok - control B: FIFO/budget T=120 idle=65.625%; hole fill changes "
          "B wait only")
    result = run_opportunity_and_ablations(args.count, args.seed, args.progress)
    report = {
        "schema": "scheduling_budget_diagnosis/v1",
        "generated_at": started.isoformat(),
        "command": _command(),
        "master_seed": args.seed,
        "count_requested": args.count,
        "attempted": len(result["rows"]),
        "valid_cases": len(result["valid"]),
        "invalid_cases": len(result["rows"]) - len(result["valid"]),
        "elapsed_seconds": round(result["elapsed_seconds"], 3),
        "saved_compare_report": COMPARE_REPORT,
        "saved_fifo_mismatches": result["saved_fifo_mismatches"],
        "saved_original_mismatches": result["saved_original_mismatches"],
        "controls": controls,
        "composition": result["composition"],
        "opportunity": result["opportunity"],
        "ablations": {
            "summaries": result["summaries"],
            "attribution": result["attribution"],
            "anchor_changes": result["anchor_changes"],
            "per_case": result["rows"],
        },
        "limitations": [
            "Opportunity categories are post-hoc hindsight only; card-count fit is not time feasibility or recoverable capacity.",
            "Ablations change lambda and/or D parameters, so admission baselines b/L and rolling decisions can change; they are not a replacement policy or a strict one-factor causal decomposition.",
            "Simulated discrete time only; Python CPU time is not part of T.",
            "No global online Pareto or production-representativeness claim.",
        ],
    }
    os.makedirs(os.path.dirname(args.output), exist_ok=True)
    with open(args.output, "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False, indent=2, sort_keys=True)
        f.write("\n")
    print(f"wrote {args.output}")
    print("opportunity all cases:")
    a = report["opportunity"]["all_cases"]
    print(f"  idle={a['total_idle_card_time']}/{a['total_capacity_card_time']} "
          f"({a['idle_fraction_pooled']*100:.2f}% pooled)")
    for k, v in a["categories"].items():
        print(f"  {k:<42} idle={v['idle_card_time']:>7} "
              f"share={v['share_of_total_idle']*100:>6.2f}% cases={v['cases']}")
    print("opportunity cap4:")
    a4 = report["opportunity"]["cap4_nodes"]
    print(f"  idle={a4['total_idle_card_time']}/{a4['total_capacity_card_time']} "
          f"({a4['idle_fraction_pooled']*100:.2f}% pooled)")
    for k, v in a4["categories"].items():
        print(f"  {k:<42} idle={v['idle_card_time']:>7} "
              f"share={v['share_of_total_idle']*100:>6.2f}% cases={v['cases']}")
    print("ablation scenarios:")
    _print_scenario_table(report["ablations"]["summaries"])
    print("anchor changes:", report["ablations"]["anchor_changes"])
    print("saved mismatches:", len(report["saved_fifo_mismatches"]),
          len(report["saved_original_mismatches"]))
    return 0 if report["invalid_cases"] == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
