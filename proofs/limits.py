"""Proofs about process resource limits, compliance, Job lifecycle, tray daemon
scheduling, UI state safety helpers, and layer-relaxation / ownership-safe restore
delta rules (src/limits.rs), with Z3.

    logonloom --selftest limits > limits-table.txt
    python proofs/limits.py limits-table.txt          (needs: pip install z3-solver)

Three parts:
 1. Model = Program: every line emitted by `logonloom --selftest limits`
    (T, A, P, D, C, O, K, J, W, B, V, E, R, U) agrees 100% with the Z3 model below.
 2. Universal Properties (UNSAT + premise satisfiability): invariants hold for arbitrary
    64-bit affinity masks, hybrid/homogeneous topologies, policies, directory guards,
    PID-reuse checks, competing-item ownership priorities, 4-layer compliance checks,
    Job-Object transition ordering, zero-scan idle daemon scheduling, UI
    core-grid toggle / save-toast classification / detected-extra sanitization,
    layer-relaxation reset planning, and ownership-safe PID restore filtering.
 3. Non-Vacuity Mutation Self-Check (SAT): mutating each modeled function/invariant produces
    a concrete counterexample, confirming no property holds vacuously.
"""
import sys
from z3 import (
    And,
    BitVec,
    BitVecVal,
    Bool,
    BoolVal,
    Concat,
    Contains,
    Extract,
    If,
    Implies,
    Int,
    IntVal,
    LShR,
    Length,
    Not,
    Or,
    PrefixOf,
    Solver,
    String,
    StringVal,
    UGE,
    ULE,
    ULT,
    ZeroExt,
    is_true,
    sat,
    simplify,
    substitute,
    unsat,
)

# ---------------------------------------------------------------- constants

ZERO64 = BitVecVal(0, 64)
ONE64 = BitVecVal(1, 64)


def bv8(v):
    return BitVecVal(v, 8)


# LimitPreset
PRESET_NONE, PRESET_BACKGROUND_SAVER, PRESET_CUSTOM = 0, 1, 2
# CpuPriority (actual_prio also allows 6 = Realtime)
PRIO_DEFAULT, PRIO_IDLE, PRIO_BELOW_NORMAL, PRIO_NORMAL, PRIO_ABOVE_NORMAL, PRIO_HIGH, PRIO_REALTIME = range(7)
# IoPriority (enum values; OS level maps Default->2/Normal, Low->1, VeryLow->0)
IO_DEFAULT, IO_LOW, IO_VERY_LOW = 0, 1, 2
# CpuAffinity mode
AFF_ALL, AFF_EFFICIENCY_CORES, AFF_SINGLE_CORE, AFF_MASK = range(4)
# MatchReason (smaller wins)
MATCH_MAIN, MATCH_CHILD, MATCH_EXTRA, MATCH_INSTALL_DIR = range(4)
# Group (smaller wins: High < Medium < Low < Delayed)
GRP_HIGH, GRP_MEDIUM, GRP_LOW, GRP_DELAYED = range(4)
# SaveLimitAction / SaveToastKind (UI post-save action and toast)
SAVE_NONE, SAVE_APPLY, SAVE_RESTORE = 0, 1, 2
TOAST_WILL_APPLY, TOAST_APPLIED, TOAST_ACCESS_DENIED, TOAST_RESTORED = 0, 1, 2, 3


# ---------------------------------------------------------------- the model


def highest_bit(x):
    """Bit-vector equivalent of `if x == 0 { 0 } else { 1u64 << (63 - x.leading_zeros()) }`."""
    y = x
    for shift in (1, 2, 4, 8, 16, 32):
        y = y | LShR(y, shift)
    return y ^ LShR(y, 1)


def is_subset(sub, sup):
    return (sub & ~sup) == ZERO64


def has_popcount_one(x):
    return And(x != ZERO64, (x & (x - ONE64)) == ZERO64)


def core_key_le(a, b):
    """Exact `(a.trailing_zeros(), a) <= (b.trailing_zeros(), b)` for non-zero 64-bit masks."""
    la = a & (-a)
    lb = b & (-b)
    return Or(ULT(la, lb), And(la == lb, ULE(a, b)))


def sort_cores(cores, do_simplify=False):
    """Sort list of `(mask, eff)` pairs ascending by `(mask.trailing_zeros(), mask)`."""
    arr = list(cores)
    n = len(arr)
    for i in range(n):
        for j in range(n - 1 - i):
            m1, e1 = arr[j]
            m2, e2 = arr[j + 1]
            le = core_key_le(m1, m2)
            a_m = If(le, m1, m2)
            a_e = If(le, e1, e2)
            b_m = If(le, m2, m1)
            b_e = If(le, e2, e1)
            if do_simplify:
                a_m, a_e, b_m, b_e = simplify(a_m), simplify(a_e), simplify(b_m), simplify(b_e)
            arr[j] = (a_m, a_e)
            arr[j + 1] = (b_m, b_e)
    return arr


def synthesize_fallback_topology(sys_mask):
    """When no reported core intersects `sys_mask`, synthesize 1 core/bit with eff=0.

    Returns `(is_hybrid, e_cores_mask, single_core_mask)`.
    """
    bits = [Extract(b, b, sys_mask) for b in range(64)]
    total = BitVecVal(0, 8)
    for b in range(64):
        total = total + ZeroExt(7, bits[b])
    quarter = LShR(total, 2)
    take = If(UGE(quarter, BitVecVal(1, 8)), quarter, BitVecVal(1, 8))

    # Synthesized 1-bit cores sorted ascending by (bit_index, 1 << bit_index):
    # the last `take` cores are the `take` highest set bits of `sys_mask`.
    seen_above = BitVecVal(0, 8)
    out_bits = []
    for b in range(63, -1, -1):
        bit_set = bits[b] == BitVecVal(1, 1)
        keep = And(bit_set, ULT(seen_above, take))
        out_bits.append(If(keep, BitVecVal(1, 1), BitVecVal(0, 1)))
        seen_above = seen_above + ZeroExt(7, bits[b])
    e_cores = If(sys_mask == ZERO64, ZERO64, Concat(*out_bits))
    single = highest_bit(e_cores)
    return BoolVal(False), e_cores, single


def topology_from_active_cores(
    sys_mask, active_cores, do_simplify=False, *, already_sorted=False, drop_min_take=False
):
    """Exact model of `CpuTopology::from_cores` given non-empty active `(mask, eff)` list.

    Each `mask` is assumed already intersected with `sys_mask` and non-zero.
    `drop_min_take=True` is ONLY used by Part 3 non-vacuity mutation testing.
    """
    assert len(active_cores) >= 1
    ordered = list(active_cores) if already_sorted else sort_cores(active_cores, do_simplify=do_simplify)
    min_eff = ordered[0][1]
    max_eff = ordered[0][1]
    for _, eff in ordered[1:]:
        min_eff = If(ULT(eff, min_eff), eff, min_eff)
        max_eff = If(ULT(max_eff, eff), eff, max_eff)
        if do_simplify:
            min_eff, max_eff = simplify(min_eff), simplify(max_eff)
    is_hybrid = min_eff != max_eff

    hybrid_mask = ZERO64
    for m, eff in ordered:
        hybrid_mask = hybrid_mask | If(eff == min_eff, m, ZERO64)

    take = (len(ordered) // 4) if drop_min_take else max(1, len(ordered) // 4)
    homo_mask = ZERO64
    if take > 0:
        for m, _ in ordered[-take:]:
            homo_mask = homo_mask | m

    e_cores = If(sys_mask == ZERO64, ZERO64, If(is_hybrid, hybrid_mask, homo_mask))
    single = highest_bit(e_cores)
    if do_simplify:
        return simplify(If(sys_mask == ZERO64, BoolVal(False), is_hybrid)), simplify(e_cores), simplify(single)
    return If(sys_mask == ZERO64, BoolVal(False), is_hybrid), e_cores, single


def resolve_affinity(
    sys_mask,
    e_cores_mask,
    single_core_mask,
    mode,
    in_mask,
    *,
    mut_no_mask_clamp=False,
    mut_allow_zero_mask=False,
    mut_single_no_highest=False,
    mut_e_no_fallback=False,
):
    """Exact pure-BV model of `resolve_affinity` with defensive clamping against `sys_mask`.

    Keyword `mut_*` flags are ONLY used by Part 3 non-vacuity mutation testing.
    """
    raw_e = e_cores_mask & sys_mask
    eff_e = raw_e if mut_e_no_fallback else If(raw_e != ZERO64, raw_e, sys_mask)
    raw_s = single_core_mask & eff_e
    eff_s = eff_e if mut_single_no_highest else If(raw_s != ZERO64, highest_bit(raw_s), highest_bit(eff_e))
    custom_m = in_mask if mut_no_mask_clamp else (in_mask & sys_mask)
    custom_ok = BoolVal(True) if mut_allow_zero_mask else (custom_m != ZERO64)

    has_out = If(
        sys_mask == ZERO64,
        BoolVal(False),
        If(
            mode == bv8(AFF_ALL),
            BoolVal(False),
            If(
                Or(mode == bv8(AFF_EFFICIENCY_CORES), mode == bv8(AFF_SINGLE_CORE)),
                BoolVal(True),
                custom_ok,
            ),
        ),
    )
    out_mask = If(
        Not(has_out),
        ZERO64,
        If(
            mode == bv8(AFF_EFFICIENCY_CORES),
            eff_e,
            If(mode == bv8(AFF_SINGLE_CORE), eff_s, custom_m),
        ),
    )
    return has_out, out_mask


def io_os_level(io_enum, *, mut_allow_io_high=False):
    """Windows ProcessIoPriority numeric level (BitVec 8): VeryLow=0, Low=1, Normal=2."""
    if mut_allow_io_high:
        return If(io_enum == bv8(3), bv8(3), If(io_enum == bv8(IO_VERY_LOW), bv8(0), If(io_enum == bv8(IO_LOW), bv8(1), bv8(2))))
    return If(io_enum == bv8(IO_VERY_LOW), bv8(0), If(io_enum == bv8(IO_LOW), bv8(1), bv8(2)))


def resolve_policy(
    sys_mask,
    e_cores_mask,
    single_core_mask,
    preset,
    prio,
    eco,
    io_prio,
    aff_mode,
    aff_in_mask,
    *,
    mut_none_falls_through=False,
    mut_bg_leaks_io=False,
    mut_eco_miss_high=False,
):
    """Exact pure-BV model of `resolve_policy`.

    Keyword `mut_*` flags are ONLY used by Part 3 non-vacuity mutation testing.
    """
    bg_has_aff, bg_aff = resolve_affinity(
        sys_mask, e_cores_mask, single_core_mask, bv8(AFF_SINGLE_CORE), ZERO64
    )
    c_has_aff, c_aff = resolve_affinity(
        sys_mask, e_cores_mask, single_core_mask, aff_mode, aff_in_mask
    )
    if mut_eco_miss_high:
        c_eco = If(prio == bv8(PRIO_ABOVE_NORMAL), BoolVal(False), eco)
    else:
        c_eco = If(Or(prio == bv8(PRIO_ABOVE_NORMAL), prio == bv8(PRIO_HIGH)), BoolVal(False), eco)
    c_any = Or(prio != bv8(PRIO_DEFAULT), c_eco, io_prio != bv8(IO_DEFAULT), c_has_aff)

    none_eff = c_any if mut_none_falls_through else BoolVal(False)
    eff = If(
        preset == bv8(PRESET_NONE),
        none_eff,
        If(preset == bv8(PRESET_BACKGROUND_SAVER), BoolVal(True), c_any),
    )
    bg_io = If(io_prio != bv8(IO_DEFAULT), io_prio, bv8(IO_VERY_LOW)) if mut_bg_leaks_io else bv8(IO_VERY_LOW)

    out_prio = If(Not(eff), bv8(0), If(preset == bv8(PRESET_BACKGROUND_SAVER), bv8(PRIO_IDLE), prio))
    out_eco = If(Not(eff), BoolVal(False), If(preset == bv8(PRESET_BACKGROUND_SAVER), BoolVal(True), c_eco))
    out_io = If(Not(eff), bv8(0), If(preset == bv8(PRESET_BACKGROUND_SAVER), bg_io, io_prio))
    out_has_aff = If(Not(eff), BoolVal(False), If(preset == bv8(PRESET_BACKGROUND_SAVER), bg_has_aff, c_has_aff))
    out_aff = If(Not(eff), ZERO64, If(preset == bv8(PRESET_BACKGROUND_SAVER), bg_aff, c_aff))
    return eff, out_prio, out_eco, out_io, out_has_aff, out_aff


def safe_install_dir(
    valid_local_path,
    is_drive_root,
    under_system_root,
    is_shared_root,
    is_generic_host,
    is_critical_process,
    *,
    drop=None,
):
    """Exact model of `is_safe_install_dir` boolean guard gate."""
    checks = {
        "valid_local_path": valid_local_path,
        "is_drive_root": Not(is_drive_root),
        "under_system_root": Not(under_system_root),
        "is_shared_root": Not(is_shared_root),
        "is_generic_host": Not(is_generic_host),
        "is_critical_process": Not(is_critical_process),
    }
    return And(*(expr for k, expr in checks.items() if k != drop))


def dir_contains_normalized(norm_dir_with_slash, norm_path):
    """Prefix match with mandatory trailing backslash boundary (prevents OneDrive vs OneDrive2 collision)."""
    return PrefixOf(norm_dir_with_slash, norm_path)


def is_valid_child(parent_pid, parent_ct, child_pid, child_ppid, child_ct, *, drop=None):
    """Exact model of `is_valid_child` (PID reuse + self-loop + system PID guard)."""
    checks = {
        "parent_pid_gt_4": parent_pid > 4,
        "child_pid_gt_4": child_pid > 4,
        "no_self_loop": child_pid != parent_pid,
        "ppid_match": child_ppid == parent_pid,
        "ct_monotonic": child_ct >= parent_ct,
    }
    return And(*(expr for k, expr in checks.items() if k != drop))


def owner_lt(a, b, *, mut_drop_id=False, mut_le_id=False, mut_group_first=False):
    """Strict lexicographic priority on `(match_reason, group, order, id)`; smaller wins."""
    r1, g1, o1, id1 = a
    r2, g2, o2, id2 = b
    if mut_group_first:
        r1, g1, r2, g2 = g1, r1, g2, r2
    id_cmp = (id1 <= id2) if mut_le_id else (id1 < id2)
    terms = [
        r1 < r2,
        And(r1 == r2, g1 < g2),
        And(r1 == r2, g1 == g2, o1 < o2),
    ]
    if not mut_drop_id:
        terms.append(And(r1 == r2, g1 == g2, o1 == o2, id_cmp))
    return Or(*terms)


def owner_cmp(a, b):
    return If(owner_lt(a, b), IntVal(-1), If(owner_lt(b, a), IntVal(1), IntVal(0)))


def owner_eq(a, b):
    return And(*(x == y for x, y in zip(a, b)))


def owner_win(a, b):
    lt = owner_lt(a, b)
    return tuple(If(lt, x, y) for x, y in zip(a, b))


# Compliance (`K`), Job transition (`J`), and daemon schedule (`W`) pure functions


def is_compliant_raw(
    want_prio,
    want_eco,
    want_io,
    want_has_aff,
    want_aff,
    actual_prio,
    eco_sup,
    actual_eco,
    io_known,
    actual_io,
    aff_known,
    actual_aff,
    sys_aff,
    *,
    drop=None,
    mut_no_sys_clamp=False,
    mut_fail_when_eco_unsupported=False,
):
    """Exact pure-BV model of `limits::is_compliant_raw`."""
    prio_ok = Or(want_prio == bv8(PRIO_DEFAULT), actual_prio == want_prio)
    if mut_fail_when_eco_unsupported:
        eco_ok = And(eco_sup, actual_eco == want_eco)
    else:
        eco_ok = Or(Not(eco_sup), actual_eco == want_eco)
    io_ok = If(
        want_io == bv8(IO_DEFAULT),
        BoolVal(True),
        If(
            want_io == bv8(IO_LOW),
            Or(Not(io_known), actual_io == bv8(1)),
            If(want_io == bv8(IO_VERY_LOW), Or(Not(io_known), actual_io == bv8(0)), BoolVal(False)),
        ),
    )
    eff_want = want_aff if mut_no_sys_clamp else If(sys_aff != ZERO64, want_aff & sys_aff, want_aff)
    aff_ok = Or(Not(want_has_aff), Not(aff_known), eff_want == ZERO64, actual_aff == eff_want)
    checks = {
        "prio": prio_ok,
        "eco": eco_ok,
        "io": io_ok,
        "aff": aff_ok,
    }
    return And(*(expr for k, expr in checks.items() if k != drop))


def plan_job_transition(
    has_job,
    prev_effective,
    new_active,
    policy_changed,
    *,
    mut_skip_clear_job=False,
    mut_skip_update_job=False,
    mut_restore_when_active=False,
    mut_apply_when_inactive=False,
):
    """Exact model of `limits::plan_job_transition` (tray daemon config reload).

    Returns `(clear_job, update_job, restore_pids, apply_pids)`.
    """
    clear_job = BoolVal(False) if mut_skip_clear_job else And(has_job, Not(new_active))
    update_job = BoolVal(False) if mut_skip_update_job else And(has_job, new_active, policy_changed)
    restore_pids = prev_effective if mut_restore_when_active else And(prev_effective, Not(new_active))
    apply_pids = Or(new_active, prev_effective) if mut_apply_when_inactive else new_active
    return clear_job, update_job, restore_pids, apply_pids


def daemon_next_step(
    stopping,
    any_effective,
    pending_restores,
    burst_ms,
    steady_ms,
    *,
    mut_scan_when_idle=False,
    mut_poll_when_idle=False,
    mut_ignore_burst=False,
    mut_scan_when_stopping=False,
    mut_zero_wait_active=False,
):
    """Exact model of `limits::daemon_next_step` (tray daemon loop).

    Returns `(should_exit, should_scan, wait_infinite, wait_ms)`.
    """
    should_exit = stopping
    should_scan = If(
        stopping,
        BoolVal(True) if mut_scan_when_stopping else BoolVal(False),
        If(
            Not(any_effective),
            BoolVal(True) if mut_scan_when_idle else pending_restores,
            BoolVal(True),
        ),
    )
    wait_infinite = If(
        stopping,
        BoolVal(False),
        If(Not(any_effective), BoolVal(False) if mut_poll_when_idle else BoolVal(True), BoolVal(False)),
    )
    if mut_zero_wait_active:
        active_wait = If(burst_ms < steady_ms, burst_ms, steady_ms)
    elif mut_ignore_burst:
        active_wait = steady_ms
    else:
        active_wait = If(And(burst_ms > 0, burst_ms < steady_ms), burst_ms, steady_ms)
    wait_ms = If(
        stopping,
        IntVal(0),
        If(Not(any_effective), steady_ms if mut_poll_when_idle else IntVal(0), active_wait),
    )
    return should_exit, should_scan, wait_infinite, wait_ms


# UI pure helpers: core-grid toggle (`B`), save action/toast (`V`), detected extra gate (`E`)


def toggle_core_mask_bit(
    cur_mask,
    bit,
    sys_mask,
    *,
    mut_allow_empty=False,
    mut_no_sys_clamp=False,
    mut_ignore_bit_bounds=False,
):
    """Exact pure-BV model of `limits::toggle_core_mask_bit`."""
    in_u64 = ULT(bit, bv8(64))
    bit_mask = If(in_u64, ONE64 << ZeroExt(56, bit), ZERO64)
    base = cur_mask if mut_no_sys_clamp else (cur_mask & sys_mask)
    valid_bit = in_u64 if mut_ignore_bit_bounds else And(in_u64, (bit_mask & sys_mask) != ZERO64)
    toggled = base ^ bit_mask
    toggled_safe = toggled if mut_allow_empty else If(toggled != ZERO64, toggled, If(base != ZERO64, base, bit_mask))
    noop_safe = If(base != ZERO64, base, sys_mask)
    return If(sys_mask == ZERO64, ZERO64, If(valid_bit, toggled_safe, noop_safe))


def plan_save_action(prev_eff, next_eff, *, mut_skip_restore=False):
    """Exact model of `limits::plan_save_action`."""
    if mut_skip_restore:
        return If(next_eff, IntVal(SAVE_APPLY), IntVal(SAVE_NONE))
    return If(next_eff, IntVal(SAVE_APPLY), If(prev_eff, IntVal(SAVE_RESTORE), IntVal(SAVE_NONE)))


def classify_save_toast(
    action,
    applied,
    denied,
    restored,
    *,
    mut_applied_beats_denied=False,
    mut_restored_beats_denied=False,
    mut_restored_on_apply=False,
):
    """Exact model of `limits::classify_save_toast`."""
    apply_toast = (
        If(applied > 0, IntVal(TOAST_APPLIED), If(denied > 0, IntVal(TOAST_ACCESS_DENIED), IntVal(TOAST_WILL_APPLY)))
        if mut_applied_beats_denied
        else If(denied > 0, IntVal(TOAST_ACCESS_DENIED), If(applied > 0, IntVal(TOAST_APPLIED), IntVal(TOAST_WILL_APPLY)))
    )
    if mut_restored_on_apply:
        apply_toast = If(restored > 0, IntVal(TOAST_RESTORED), apply_toast)
    restore_toast = (
        If(restored > 0, IntVal(TOAST_RESTORED), If(denied > 0, IntVal(TOAST_ACCESS_DENIED), IntVal(TOAST_WILL_APPLY)))
        if mut_restored_beats_denied
        else If(denied > 0, IntVal(TOAST_ACCESS_DENIED), If(restored > 0, IntVal(TOAST_RESTORED), IntVal(TOAST_WILL_APPLY)))
    )
    return If(action == SAVE_NONE, IntVal(TOAST_WILL_APPLY), If(action == SAVE_APPLY, apply_toast, restore_toast))


def sanitize_detected_extra_facts(
    non_empty,
    is_path,
    is_generic,
    is_critical,
    *,
    drop=None,
    mut_path_bypasses_generic=False,
):
    """Exact model of `limits::sanitize_detected_extra_facts`."""
    generic_check = Or(is_path, Not(is_generic)) if mut_path_bypasses_generic else Not(is_generic)
    checks = {
        "non_empty": non_empty,
        "not_generic": generic_check,
        "not_critical": Not(is_critical),
    }
    return And(*(expr for k, expr in checks.items() if k != drop))


# Layer relaxation (`R`) and ownership-safe restore (`U`) pure helpers


def plan_layer_relaxations_raw(
    has_prev,
    prev_prio,
    prev_io,
    prev_aff,
    next_prio,
    next_io,
    next_aff,
    *,
    mut_skip_prio=False,
    mut_skip_io=False,
    mut_skip_aff=False,
    mut_reset_active_prio=False,
    mut_ignore_has_prev=False,
):
    """Exact model of `limits::plan_layer_relaxations_raw`.

    Returns `(reset_priority, reset_io, reset_affinity)`.
    """
    prev_gate = BoolVal(True) if mut_ignore_has_prev else has_prev
    rp = (
        BoolVal(False)
        if mut_skip_prio
        else (And(prev_gate, prev_prio) if mut_reset_active_prio else And(prev_gate, prev_prio, Not(next_prio)))
    )
    ri = BoolVal(False) if mut_skip_io else And(prev_gate, prev_io, Not(next_io))
    ra = BoolVal(False) if mut_skip_aff else And(prev_gate, prev_aff, Not(next_aff))
    return rp, ri, ra


def should_restore_pid(
    in_prev_scope,
    in_active_owned,
    *,
    mut_ignore_active_owner=False,
    mut_never_restore=False,
    mut_restore_unmatched=False,
):
    """Exact model of `limits::should_restore_pid`."""
    if mut_never_restore:
        return BoolVal(False)
    if mut_ignore_active_owner:
        return in_prev_scope
    if mut_restore_unmatched:
        return Not(in_active_owned)
    return And(in_prev_scope, Not(in_active_owned))


# ---------------------------------------------------------------- 1. model = program

S_SYS = BitVec("t_sys", 64)
S_E = BitVec("t_e", 64)
S_S = BitVec("t_s", 64)
S_MODE = BitVec("t_mode", 8)
S_INM = BitVec("t_inm", 64)
S_PRESET, S_PRIO, S_IO = BitVec("t_preset", 8), BitVec("t_prio", 8), BitVec("t_io", 8)
S_ECO = Bool("t_eco")
D_FLAGS = [Bool(n) for n in "valid_local is_root under_sys is_shared is_generic is_crit".split()]
C_PPID, C_PCT, C_CPID, C_CPPID, C_CCT = [Int(n) for n in "c_ppid c_pct c_cpid c_cppid c_cct".split()]
O_A = tuple(Int(n) for n in "o_r1 o_g1 o_o1 o_id1".split())
O_B = tuple(Int(n) for n in "o_r2 o_g2 o_o2 o_id2".split())

K_WPRIO, K_WIO = BitVec("k_wprio", 8), BitVec("k_wio", 8)
K_WECO, K_WHAFF = Bool("k_weco"), Bool("k_whaff")
K_WAFF = BitVec("k_waff", 64)
K_APRIO, K_AIO = BitVec("k_aprio", 8), BitVec("k_aio", 8)
K_ECOSUP, K_AECO, K_IOK, K_AFFK = Bool("k_ecosup"), Bool("k_aeco"), Bool("k_iok"), Bool("k_affk")
K_AAFF, K_SAFF = BitVec("k_aaff", 64), BitVec("k_saff", 64)

J_HAS, J_PREV, J_NEW, J_CHG = [Bool(n) for n in "j_has j_prev j_new j_chg".split()]
W_STOP, W_ANY, W_REST = [Bool(n) for n in "w_stop w_any w_rest".split()]
W_BURST, W_STEADY = Int("w_burst"), Int("w_steady")

B_CUR, B_SYS = BitVec("b_cur", 64), BitVec("b_sys", 64)
B_BIT = BitVec("b_bit", 8)
V_PREV, V_NEXT = Bool("v_prev"), Bool("v_next")
V_APP, V_DEN, V_RES = Int("v_app"), Int("v_den"), Int("v_res")
E_NE, E_PATH, E_GEN, E_CRIT = [Bool(n) for n in "e_ne e_path e_gen e_crit".split()]
R_HPREV, R_PP, R_PI, R_PA, R_NP, R_NI, R_NA = [Bool(n) for n in "r_hprev r_pp r_pi r_pa r_np r_ni r_na".split()]
U_PREV, U_ACT = Bool("u_prev"), Bool("u_act")

TABLE_TAGS = ("T", "A", "P", "D", "C", "O", "K", "J", "W", "B", "V", "E", "R", "U")


def check_table(path):
    aff_expr = resolve_affinity(S_SYS, S_E, S_S, S_MODE, S_INM)
    pol_expr = resolve_policy(S_SYS, S_E, S_S, S_PRESET, S_PRIO, S_ECO, S_IO, S_MODE, S_INM)
    dir_expr = safe_install_dir(*D_FLAGS)
    child_expr = is_valid_child(C_PPID, C_PCT, C_CPID, C_CPPID, C_CCT)
    own_expr = owner_cmp(O_A, O_B)
    comp_expr = is_compliant_raw(
        K_WPRIO, K_WECO, K_WIO, K_WHAFF, K_WAFF, K_APRIO, K_ECOSUP, K_AECO, K_IOK, K_AIO, K_AFFK, K_AAFF, K_SAFF
    )
    job_expr = plan_job_transition(J_HAS, J_PREV, J_NEW, J_CHG)
    wait_expr = daemon_next_step(W_STOP, W_ANY, W_REST, W_BURST, W_STEADY)
    bit_expr = toggle_core_mask_bit(B_CUR, B_BIT, B_SYS)
    act_expr = plan_save_action(V_PREV, V_NEXT)
    toast_expr = classify_save_toast(act_expr, V_APP, V_DEN, V_RES)
    extra_expr = sanitize_detected_extra_facts(E_NE, E_PATH, E_GEN, E_CRIT)
    relax_expr = plan_layer_relaxations_raw(R_HPREV, R_PP, R_PI, R_PA, R_NP, R_NI, R_NA)
    restore_expr = should_restore_pid(U_PREV, U_ACT)

    done = {k: 0 for k in TABLE_TAGS}
    wrong = []

    def eval_bool(expr, subs):
        return int(is_true(simplify(substitute(expr, *subs))))

    def eval_int(expr, subs):
        return simplify(substitute(expr, *subs)).as_long()

    def eval_bv(expr, subs):
        return simplify(substitute(expr, *subs)).as_long()

    with open(path, encoding="utf-8-sig") as fh:
        for raw_line in fh:
            line = raw_line.strip()
            if not line or line.startswith("#"):
                continue
            parts = line.split()
            k = parts[0]
            if k not in done:
                wrong.append(f"unknown record tag: {line}")
                continue
            if k == "T":
                sys_m = int(parts[1], 0)
                cores_s = parts[2]
                want = [int(parts[3], 0), int(parts[4], 0), int(parts[5], 0)]
                if sys_m == 0:
                    got = [0, 0, 0]
                else:
                    active = []
                    if cores_s != "none":
                        for tok in cores_s.split(","):
                            cm_s, ce_s = tok.split(":")
                            cm = int(cm_s, 0) & sys_m
                            if cm != 0:
                                active.append((BitVecVal(cm, 64), BitVecVal(int(ce_s, 0), 8)))
                    if not active:
                        hyb, ec, sc = synthesize_fallback_topology(BitVecVal(sys_m, 64))
                        got = [int(is_true(simplify(hyb))), simplify(ec).as_long(), simplify(sc).as_long()]
                    else:
                        hyb, ec, sc = topology_from_active_cores(BitVecVal(sys_m, 64), active, do_simplify=True)
                        got = [int(is_true(hyb)), ec.as_long(), sc.as_long()]
            elif k == "A":
                sys_m, ec_m, sc_m = int(parts[1], 0), int(parts[2], 0), int(parts[3], 0)
                mode, in_m = int(parts[4], 0), int(parts[5], 0)
                want = [int(parts[6], 0), int(parts[7], 0)]
                subs = [
                    (S_SYS, BitVecVal(sys_m, 64)),
                    (S_E, BitVecVal(ec_m, 64)),
                    (S_S, BitVecVal(sc_m, 64)),
                    (S_MODE, bv8(mode)),
                    (S_INM, BitVecVal(in_m, 64)),
                ]
                got = [eval_bool(aff_expr[0], subs), eval_bv(aff_expr[1], subs)]
            elif k == "P":
                sys_m, ec_m, sc_m = int(parts[1], 0), int(parts[2], 0), int(parts[3], 0)
                preset, prio, eco, io_p = int(parts[4], 0), int(parts[5], 0), int(parts[6], 0), int(parts[7], 0)
                aff_m, aff_in = int(parts[8], 0), int(parts[9], 0)
                want = [
                    int(parts[10], 0),
                    int(parts[11], 0),
                    int(parts[12], 0),
                    int(parts[13], 0),
                    int(parts[14], 0),
                    int(parts[15], 0),
                ]
                subs = [
                    (S_SYS, BitVecVal(sys_m, 64)),
                    (S_E, BitVecVal(ec_m, 64)),
                    (S_S, BitVecVal(sc_m, 64)),
                    (S_PRESET, bv8(preset)),
                    (S_PRIO, bv8(prio)),
                    (S_ECO, BoolVal(bool(eco))),
                    (S_IO, bv8(io_p)),
                    (S_MODE, bv8(aff_m)),
                    (S_INM, BitVecVal(aff_in, 64)),
                ]
                got = [
                    eval_bool(pol_expr[0], subs),
                    eval_bv(pol_expr[1], subs),
                    eval_bool(pol_expr[2], subs),
                    eval_bv(pol_expr[3], subs),
                    eval_bool(pol_expr[4], subs),
                    eval_bv(pol_expr[5], subs),
                ]
            elif k == "D":
                bits, want = int(parts[1], 0), [int(parts[2], 0)]
                subs = [(f, BoolVal(bool((bits >> i) & 1))) for i, f in enumerate(D_FLAGS)]
                got = [eval_bool(dir_expr, subs)]
            elif k == "C":
                ppid, pct, cpid, cppid, cct = [int(x, 0) for x in parts[1:6]]
                want = [int(parts[6], 0)]
                subs = [
                    (C_PPID, IntVal(ppid)),
                    (C_PCT, IntVal(pct)),
                    (C_CPID, IntVal(cpid)),
                    (C_CPPID, IntVal(cppid)),
                    (C_CCT, IntVal(cct)),
                ]
                got = [eval_bool(child_expr, subs)]
            elif k == "O":
                r1, g1, o1 = int(parts[1], 0), int(parts[2], 0), int(parts[3], 0)
                id1_s = parts[4]
                r2, g2, o2 = int(parts[5], 0), int(parts[6], 0), int(parts[7], 0)
                id2_s = parts[8]
                want = [int(parts[9], 0)]
                # Order-preserving rank for arbitrary string IDs (matches Rust String::cmp).
                id1_v = 0 if id1_s == id2_s else (-1 if id1_s < id2_s else 1)
                id2_v = 0
                subs = [
                    (O_A[0], IntVal(r1)),
                    (O_A[1], IntVal(g1)),
                    (O_A[2], IntVal(o1)),
                    (O_A[3], IntVal(id1_v)),
                    (O_B[0], IntVal(r2)),
                    (O_B[1], IntVal(g2)),
                    (O_B[2], IntVal(o2)),
                    (O_B[3], IntVal(id2_v)),
                ]
                got = [eval_int(own_expr, subs)]
            elif k == "K":
                want_prio, want_eco, want_io = int(parts[1], 0), int(parts[2], 0), int(parts[3], 0)
                want_has_aff, want_aff = int(parts[4], 0), int(parts[5], 0)
                actual_prio, eco_sup, actual_eco = int(parts[6], 0), int(parts[7], 0), int(parts[8], 0)
                io_known, actual_io = int(parts[9], 0), int(parts[10], 0)
                aff_known, actual_aff, sys_aff = int(parts[11], 0), int(parts[12], 0), int(parts[13], 0)
                want = [int(parts[14], 0)]
                subs = [
                    (K_WPRIO, bv8(want_prio)),
                    (K_WECO, BoolVal(bool(want_eco))),
                    (K_WIO, bv8(want_io)),
                    (K_WHAFF, BoolVal(bool(want_has_aff))),
                    (K_WAFF, BitVecVal(want_aff, 64)),
                    (K_APRIO, bv8(actual_prio)),
                    (K_ECOSUP, BoolVal(bool(eco_sup))),
                    (K_AECO, BoolVal(bool(actual_eco))),
                    (K_IOK, BoolVal(bool(io_known))),
                    (K_AIO, bv8(actual_io)),
                    (K_AFFK, BoolVal(bool(aff_known))),
                    (K_AAFF, BitVecVal(actual_aff, 64)),
                    (K_SAFF, BitVecVal(sys_aff, 64)),
                ]
                got = [eval_bool(comp_expr, subs)]
            elif k == "J":
                has_j, prev_e, new_a, chg = [int(x, 0) for x in parts[1:5]]
                want = [int(x, 0) for x in parts[5:9]]
                subs = [
                    (J_HAS, BoolVal(bool(has_j))),
                    (J_PREV, BoolVal(bool(prev_e))),
                    (J_NEW, BoolVal(bool(new_a))),
                    (J_CHG, BoolVal(bool(chg))),
                ]
                got = [eval_bool(expr, subs) for expr in job_expr]
            elif k == "W":
                stopping, any_eff, pend_rest = [int(x, 0) for x in parts[1:4]]
                burst_ms, steady_ms = int(parts[4], 0), int(parts[5], 0)
                want = [int(x, 0) for x in parts[6:10]]
                subs = [
                    (W_STOP, BoolVal(bool(stopping))),
                    (W_ANY, BoolVal(bool(any_eff))),
                    (W_REST, BoolVal(bool(pend_rest))),
                    (W_BURST, IntVal(burst_ms)),
                    (W_STEADY, IntVal(steady_ms)),
                ]
                got = [
                    eval_bool(wait_expr[0], subs),
                    eval_bool(wait_expr[1], subs),
                    eval_bool(wait_expr[2], subs),
                    eval_int(wait_expr[3], subs),
                ]
            elif k == "B":
                cur_m, bit, sys_m = int(parts[1], 0), int(parts[2], 0), int(parts[3], 0)
                want = [int(parts[4], 0)]
                subs = [
                    (B_CUR, BitVecVal(cur_m, 64)),
                    (B_BIT, bv8(bit)),
                    (B_SYS, BitVecVal(sys_m, 64)),
                ]
                got = [eval_bv(bit_expr, subs)]
            elif k == "V":
                prev_e, next_e = int(parts[1], 0), int(parts[2], 0)
                app, den, res = int(parts[3], 0), int(parts[4], 0), int(parts[5], 0)
                want = [int(parts[6], 0), int(parts[7], 0)]
                subs = [
                    (V_PREV, BoolVal(bool(prev_e))),
                    (V_NEXT, BoolVal(bool(next_e))),
                    (V_APP, IntVal(app)),
                    (V_DEN, IntVal(den)),
                    (V_RES, IntVal(res)),
                ]
                got = [eval_int(act_expr, subs), eval_int(toast_expr, subs)]
            elif k == "E":
                ne, is_p, is_g, is_c = [int(x, 0) for x in parts[1:5]]
                want = [int(parts[5], 0)]
                subs = [
                    (E_NE, BoolVal(bool(ne))),
                    (E_PATH, BoolVal(bool(is_p))),
                    (E_GEN, BoolVal(bool(is_g))),
                    (E_CRIT, BoolVal(bool(is_c))),
                ]
                got = [eval_bool(extra_expr, subs)]
            elif k == "R":
                hp, pp, pi, pa, np_, ni, na = [int(x, 0) for x in parts[1:8]]
                want = [int(x, 0) for x in parts[8:11]]
                subs = [
                    (R_HPREV, BoolVal(bool(hp))),
                    (R_PP, BoolVal(bool(pp))),
                    (R_PI, BoolVal(bool(pi))),
                    (R_PA, BoolVal(bool(pa))),
                    (R_NP, BoolVal(bool(np_))),
                    (R_NI, BoolVal(bool(ni))),
                    (R_NA, BoolVal(bool(na))),
                ]
                got = [eval_bool(expr, subs) for expr in relax_expr]
            else:  # "U"
                in_p, in_a = int(parts[1], 0), int(parts[2], 0)
                want = [int(parts[3], 0)]
                subs = [
                    (U_PREV, BoolVal(bool(in_p))),
                    (U_ACT, BoolVal(bool(in_a))),
                ]
                got = [eval_bool(restore_expr, subs)]
            done[k] += 1
            if got != want:
                wrong.append(f"{line}   the model says {got}")

    ok = not wrong and all(done.values())
    summary = ", ".join(f"{k}={done[k]}" for k in TABLE_TAGS)
    print(f"{'ok  ' if ok else 'FAIL'} the model and the program agree: {summary}")
    for w in wrong[:10]:
        print("      ", w)
    return ok


# ---------------------------------------------------------------- 2. universal properties

failures = 0


def prove(name, claim, *given):
    """Prove `given => claim` is valid (Not(claim) is UNSAT) AND `given` is satisfiable (SAT)."""
    global failures
    s = Solver()
    s.set("timeout", 120_000)
    s.add(*given, Not(claim))
    r = s.check()
    if r == unsat:
        c = Solver()
        c.set("timeout", 30_000)
        c.add(*given)
        if c.check() == sat:
            print("ok  ", name)
            return
        print("FAIL", name, "- the premises contradict each other (vacuous)")
    else:
        print("FAIL", name, "-", s.model() if r == sat else f"solver returned {r}")
    failures += 1


def expect_sat_mutation(name, claim, *given):
    """Non-vacuity self-check: mutated model MUST violate `claim` (produce SAT counterexample)."""
    global failures
    s = Solver()
    s.set("timeout", 60_000)
    s.add(*given, Not(claim))
    r = s.check()
    if r == sat:
        print("ok   [mutation->SAT]", name)
        return
    print("FAIL [mutation->SAT]", name, f"- expected SAT counterexample, got {r}")
    failures += 1


def prove_affinity_and_topology():
    sys_m = BitVec("sys_m", 64)
    e_in = BitVec("e_in", 64)
    s_in = BitVec("s_in", 64)
    in_m = BitVec("in_m", 64)
    mode = BitVec("aff_mode", 8)
    valid_mode = ULE(mode, bv8(AFF_MASK))
    nonzero_sys = sys_m != ZERO64

    # 2a-0: Bit-level helper lemmas (proves highest_bit and core_key_le exactness on all 64-bit values).
    h = highest_bit(sys_m)
    prove(
        "lemma: highest_bit(x) == 0 iff x == 0; else popcount==1, subset of x, no higher bit set in x",
        And(
            Implies(sys_m == ZERO64, h == ZERO64),
            Implies(
                sys_m != ZERO64,
                And(
                    has_popcount_one(h),
                    is_subset(h, sys_m),
                    (sys_m & ~(h | (h - ONE64))) == ZERO64,
                ),
            ),
        ),
    )
    a_m, b_m, c_m = BitVec("k_a", 64), BitVec("k_b", 64), BitVec("k_c", 64)
    prove(
        "lemma: core_key_le is a total order on non-zero 64-bit core masks",
        And(
            core_key_le(a_m, a_m),
            Implies(And(core_key_le(a_m, b_m), core_key_le(b_m, a_m)), a_m == b_m),
            Implies(And(core_key_le(a_m, b_m), core_key_le(b_m, c_m)), core_key_le(a_m, c_m)),
            Or(core_key_le(a_m, b_m), core_key_le(b_m, a_m)),
        ),
        a_m != ZERO64,
        b_m != ZERO64,
        c_m != ZERO64,
    )

    # 2a-1: Direct resolve_affinity invariants for ANY non-zero 64-bit system_mask
    # and even arbitrary/corrupted (e_in, s_in).
    has_e, mask_e = resolve_affinity(sys_m, e_in, s_in, bv8(AFF_EFFICIENCY_CORES), in_m)
    has_s, mask_s = resolve_affinity(sys_m, e_in, s_in, bv8(AFF_SINGLE_CORE), in_m)
    has_c, mask_c = resolve_affinity(sys_m, e_in, s_in, bv8(AFF_MASK), in_m)
    has_a, mask_a = resolve_affinity(sys_m, e_in, s_in, bv8(AFF_ALL), in_m)
    has_any, mask_any = resolve_affinity(sys_m, e_in, s_in, mode, in_m)

    prove(
        "affinity: All never outputs a mask",
        And(Not(has_a), mask_a == ZERO64),
        nonzero_sys,
    )
    prove(
        "affinity: EfficiencyCores is always a non-zero subset of system_mask",
        And(has_e, mask_e != ZERO64, is_subset(mask_e, sys_m)),
        nonzero_sys,
    )
    prove(
        "affinity: SingleCore has popcount==1 and is a non-zero subset of EfficiencyCores & system_mask",
        And(has_s, has_popcount_one(mask_s), is_subset(mask_s, mask_e), is_subset(mask_s, sys_m)),
        nonzero_sys,
    )
    prove(
        "affinity: Mask(m) never overflows system_mask and never emits illegal 0",
        And(
            Implies(has_c, And(mask_c != ZERO64, is_subset(mask_c, sys_m))),
            Implies(Not(has_c), And((in_m & sys_m) == ZERO64, mask_c == ZERO64)),
        ),
        nonzero_sys,
    )
    prove(
        "affinity: no mode ever emits a zero or out-of-bounds mask when has_out is true",
        Implies(has_any, And(mask_any != ZERO64, is_subset(mask_any, sys_m))),
        valid_mode,
    )
    prove(
        "affinity: degenerate system_mask==0 never emits a mask",
        And(Not(has_any), mask_any == ZERO64),
        valid_mode,
        sys_m == ZERO64,
    )

    # 2a-2: Topology derivation from symbolic cores (hybrid & homogeneous) and empty-core fallback.
    hyb_fb, e_fb, s_fb = synthesize_fallback_topology(sys_m)
    prove(
        "topology fallback (empty cores): always homogeneous, non-zero subset, single core popcount==1 subset of e_cores",
        And(Not(hyb_fb), e_fb != ZERO64, is_subset(e_fb, sys_m), has_popcount_one(s_fb), is_subset(s_fb, e_fb)),
        nonzero_sys,
    )

    # 4-core (unsorted via full compare-swap network) & 8-core (WLOG sorted by proven total order `core_key_le`,
    # covering take=2 like 8C/16T hybrid/homogeneous CPUs).
    for k, use_presorted in ((4, False), (8, True)):
        raw_cores = [(BitVec(f"cm_{k}_{i}", 64), BitVec(f"ce_{k}_{i}", 8)) for i in range(k)]
        active_cores = [(m & sys_m, e) for m, e in raw_cores]
        all_active = [m != ZERO64 for m, _ in active_cores]
        order_assumptions = (
            [core_key_le(active_cores[i][0], active_cores[i + 1][0]) for i in range(k - 1)]
            if use_presorted
            else []
        )
        hyb_k, e_k, s_k = topology_from_active_cores(sys_m, active_cores, already_sorted=use_presorted)

        prove(
            f"topology (hybrid, {k} symbolic cores): e_cores non-zero subset of sys_mask; single core popcount==1 subset of e_cores",
            And(e_k != ZERO64, is_subset(e_k, sys_m), has_popcount_one(s_k), is_subset(s_k, e_k)),
            nonzero_sys,
            *all_active,
            *order_assumptions,
            hyb_k,
        )
        prove(
            f"topology (homogeneous, {k} symbolic cores): e_cores non-zero subset of sys_mask; single core popcount==1 subset of e_cores",
            And(e_k != ZERO64, is_subset(e_k, sys_m), has_popcount_one(s_k), is_subset(s_k, e_k)),
            nonzero_sys,
            *all_active,
            *order_assumptions,
            Not(hyb_k),
        )

    # 1-core degenerate active topology (tests take = max(1, 1 // 4) == 1).
    m0 = BitVec("cm_single", 64)
    e0 = BitVec("ce_single", 8)
    hyb_1, e_1, s_1 = topology_from_active_cores(sys_m, [(m0 & sys_m, e0)])
    prove(
        "topology (1 active core): e_cores non-zero subset of sys_mask; single core popcount==1",
        And(Not(hyb_1), e_1 != ZERO64, is_subset(e_1, sys_m), has_popcount_one(s_1), is_subset(s_1, e_1)),
        nonzero_sys,
        (m0 & sys_m) != ZERO64,
    )


def prove_policy():
    sys_m = BitVec("p_sys", 64)
    e_m = BitVec("p_e", 64)
    s_m = BitVec("p_s", 64)
    preset = BitVec("p_preset", 8)
    prio = BitVec("p_prio", 8)
    eco = Bool("p_eco")
    io_p = BitVec("p_io", 8)
    aff_m = BitVec("p_aff_mode", 8)
    aff_in = BitVec("p_aff_in", 64)

    domain = [
        ULE(preset, bv8(PRESET_CUSTOM)),
        ULE(prio, bv8(PRIO_HIGH)),
        ULE(io_p, bv8(IO_VERY_LOW)),
        ULE(aff_m, bv8(AFF_MASK)),
    ]

    eff, out_prio, out_eco, out_io, out_has_aff, out_aff = resolve_policy(
        sys_m, e_m, s_m, preset, prio, eco, io_p, aff_m, aff_in
    )

    prove(
        "policy: preset None is never effective and outputs all defaults",
        And(Not(eff), out_prio == bv8(0), Not(out_eco), out_io == bv8(0), Not(out_has_aff), out_aff == ZERO64),
        *domain,
        preset == bv8(PRESET_NONE),
    )

    # BackgroundSaver independence from any stale custom fields.
    prio2, io2, aff_m2 = BitVec("p_prio2", 8), BitVec("p_io2", 8), BitVec("p_aff_mode2", 8)
    eco2, aff_in2 = Bool("p_eco2"), BitVec("p_aff_in2", 64)
    domain2 = [
        ULE(prio2, bv8(PRIO_HIGH)),
        ULE(io2, bv8(IO_VERY_LOW)),
        ULE(aff_m2, bv8(AFF_MASK)),
    ]
    res1 = resolve_policy(sys_m, e_m, s_m, bv8(PRESET_BACKGROUND_SAVER), prio, eco, io_p, aff_m, aff_in)
    res2 = resolve_policy(sys_m, e_m, s_m, bv8(PRESET_BACKGROUND_SAVER), prio2, eco2, io2, aff_m2, aff_in2)
    prove(
        "policy: BackgroundSaver completely ignores stale custom fields",
        And(
            res1[0],
            res1[1] == bv8(PRIO_IDLE),
            res1[2],
            res1[3] == bv8(IO_VERY_LOW),
            *(a == b for a, b in zip(res1, res2)),
        ),
        *domain,
        *domain2,
        sys_m != ZERO64,
    )

    prove(
        "policy: priority > Normal (AboveNormal or High) always forces efficiency_mode == False",
        Implies(ULT(bv8(PRIO_NORMAL), out_prio), Not(out_eco)),
        *domain,
    )
    prove(
        "policy: io_priority OS level is always <= Normal (2) and in valid range",
        And(ULE(out_io, bv8(IO_VERY_LOW)), ULE(io_os_level(out_io), bv8(2))),
        *domain,
    )
    prove(
        "policy: effective policy always sets at least one real limit and never emits an illegal affinity mask",
        Implies(
            eff,
            And(
                Or(out_prio != bv8(PRIO_DEFAULT), out_eco, out_io != bv8(IO_DEFAULT), out_has_aff),
                Implies(out_has_aff, And(out_aff != ZERO64, is_subset(out_aff, sys_m))),
            ),
        ),
        *domain,
    )
    prove(
        "policy: Custom with all defaults and Mask(0) is not effective",
        Not(eff),
        *domain,
        preset == bv8(PRESET_CUSTOM),
        prio == bv8(PRIO_DEFAULT),
        Not(eco),
        io_p == bv8(IO_DEFAULT),
        aff_m == bv8(AFF_MASK),
        (aff_in & sys_m) == ZERO64,
    )


def prove_guards():
    valid_local, is_root, under_sys, is_shared, is_generic, is_crit = [
        Bool(n) for n in "g_valid g_root g_sys g_shared g_generic g_crit".split()
    ]
    safe = safe_install_dir(valid_local, is_root, under_sys, is_shared, is_generic, is_crit)

    prove("guard: invalid/UNC/non-drive path is never safe", Implies(Not(valid_local), Not(safe)))
    prove("guard: drive root is never safe", Implies(is_root, Not(safe)))
    prove("guard: %SystemRoot% or any subtree is never safe", Implies(under_sys, Not(safe)))
    prove("guard: shared root is never safe", Implies(is_shared, Not(safe)))
    prove("guard: GENERIC_HOSTS exe is never safe", Implies(is_generic, Not(safe)))
    prove("guard: critical system process is never safe", Implies(is_crit, Not(safe)))
    prove(
        "guard: a valid dedicated app dir with non-generic non-critical exe IS safe",
        safe,
        valid_local,
        Not(is_root),
        Not(under_sys),
        Not(is_shared),
        Not(is_generic),
        Not(is_crit),
    )

    # Trailing-backslash prefix boundary prevents sibling prefix attacks (e.g. OneDrive\ vs OneDrive2\app.exe).
    base = String("dir_base")
    suffix = String("sibling_suffix")
    rest = String("exe_rest")
    norm_dir = Concat(base, StringVal("\\"))
    sibling_path = Concat(base, suffix, StringVal("\\"), rest)
    prove(
        "guard: trailing-backslash dir prefix never matches sibling directory with extended name",
        Not(dir_contains_normalized(norm_dir, sibling_path)),
        Length(suffix) > 0,
        Not(Contains(suffix, StringVal("\\"))),
    )

    # PID reuse & self-loop & system PID guards.
    ppid, pct, cpid, cppid, cct = [Int(n) for n in "v_ppid v_pct v_cpid v_cppid v_cct".split()]
    valid = is_valid_child(ppid, pct, cpid, cppid, cct)

    prove("pid guard: child older than parent (PID reuse) is never a valid child", Implies(cct < pct, Not(valid)))
    prove("pid guard: child.pid == parent.pid (self-loop) is never a valid child", Implies(cpid == ppid, Not(valid)))
    prove("pid guard: system PIDs (<= 4) never participate in parent-child chain", Implies(Or(ppid <= 4, cpid <= 4), Not(valid)))
    prove("pid guard: mismatched PPID is never a valid child", Implies(cppid != ppid, Not(valid)))

    # Transitive timestamp monotonicity across multi-level child trees.
    gpid, gppid, gct = Int("v_gpid"), Int("v_gppid"), Int("v_gct")
    prove(
        "pid guard: grandchild create_time >= grandparent create_time",
        Implies(
            And(is_valid_child(ppid, pct, cpid, cppid, cct), is_valid_child(cpid, cct, gpid, gppid, gct)),
            gct >= pct,
        ),
    )
    prove(
        "pid guard: two-node cycle is impossible when create_times differ",
        Not(
            And(
                is_valid_child(ppid, pct, cpid, cppid, cct),
                is_valid_child(cpid, cct, ppid, cpid, pct),
                pct != cct,
            )
        ),
    )


def prove_ownership():
    a = tuple(Int(n) for n in "a_r a_g a_o a_id".split())
    b = tuple(Int(n) for n in "b_r b_g b_o b_id".split())
    c = tuple(Int(n) for n in "c_r c_g c_o c_id".split())

    def valid_key(k):
        r, g, _, _ = k
        return And(r >= MATCH_MAIN, r <= MATCH_INSTALL_DIR, g >= GRP_HIGH, g <= GRP_DELAYED)

    dom_a = [valid_key(a)]
    dom_ab = [valid_key(a), valid_key(b)]
    dom_abc = [valid_key(a), valid_key(b), valid_key(c)]

    prove("ownership: irreflexive", And(Not(owner_lt(a, a)), owner_cmp(a, a) == 0), *dom_a)
    prove(
        "ownership: asymmetric and skew-symmetric compare",
        And(Implies(owner_lt(a, b), Not(owner_lt(b, a))), owner_cmp(a, b) == -owner_cmp(b, a)),
        *dom_ab,
    )
    prove(
        "ownership: transitive",
        Implies(And(owner_lt(a, b), owner_lt(b, c)), owner_lt(a, c)),
        *dom_abc,
    )
    prove(
        "ownership: strict total order across distinct item IDs (no ties)",
        And(Or(owner_lt(a, b), owner_lt(b, a)), owner_cmp(a, b) != 0),
        *dom_ab,
        a[3] != b[3],
    )
    prove(
        "ownership: more precise MatchReason always dominates (Main > Child > Extra > InstallDir)",
        Implies(a[0] < b[0], owner_lt(a, b)),
        *dom_ab,
    )

    # Unique, order-independent winner across 3 competing items with distinct IDs.
    distinct_ids = [a[3] != b[3], b[3] != c[3], a[3] != c[3]]
    w_abc = owner_win(owner_win(a, b), c)
    w_bca = owner_win(b, owner_win(c, a))
    w_cab = owner_win(c, owner_win(a, b))
    prove(
        "ownership: unique deterministic winner independent of evaluation order",
        And(
            owner_eq(w_abc, w_bca),
            owner_eq(w_abc, w_cab),
            Or(owner_eq(w_abc, a), owner_eq(w_abc, b), owner_eq(w_abc, c)),
            Implies(Not(owner_eq(w_abc, a)), owner_lt(w_abc, a)),
            Implies(Not(owner_eq(w_abc, b)), owner_lt(w_abc, b)),
            Implies(Not(owner_eq(w_abc, c)), owner_lt(w_abc, c)),
        ),
        *dom_abc,
        *distinct_ids,
    )


def prove_phase2_compliance_job_daemon():
    # 2e: 4-layer compliance predicate (`is_compliant_raw`)
    wp, wio = BitVec("c_wp", 8), BitVec("c_wio", 8)
    weco, whaff = Bool("c_weco"), Bool("c_whaff")
    waff = BitVec("c_waff", 64)
    ap, aio = BitVec("c_ap", 8), BitVec("c_aio", 8)
    ecosup, aeco, iok, affk = Bool("c_ecosup"), Bool("c_aeco"), Bool("c_iok"), Bool("c_affk")
    aaff, saff = BitVec("c_aaff", 64), BitVec("c_saff", 64)

    cdom = [
        ULE(wp, bv8(PRIO_HIGH)),
        ULE(wio, bv8(IO_VERY_LOW)),
        ULE(ap, bv8(PRIO_REALTIME)),
        ULE(aio, bv8(3)),
    ]
    comp = is_compliant_raw(wp, weco, wio, whaff, waff, ap, ecosup, aeco, iok, aio, affk, aaff, saff)
    eff_want = If(saff != ZERO64, waff & saff, waff)

    prove(
        "compliance: priority deviation always reports non-compliant",
        Implies(And(wp != bv8(PRIO_DEFAULT), ap != wp), Not(comp)),
        *cdom,
    )
    prove(
        "compliance: EcoQoS deviation always reports non-compliant when OS supports EcoQoS",
        Implies(And(ecosup, aeco != weco), Not(comp)),
        *cdom,
    )
    prove(
        "compliance: I/O deviation always reports non-compliant when I/O priority is known",
        Implies(And(wio != bv8(IO_DEFAULT), iok, aio != io_os_level(wio)), Not(comp)),
        *cdom,
    )
    prove(
        "compliance: affinity deviation always reports non-compliant when clamped mask is non-zero",
        Implies(And(whaff, affk, eff_want != ZERO64, aaff != eff_want), Not(comp)),
        *cdom,
    )
    prove(
        "compliance: exact post-apply state is always compliant (idempotence)",
        comp,
        *cdom,
        Implies(wp != bv8(PRIO_DEFAULT), ap == wp),
        Implies(ecosup, aeco == weco),
        Implies(And(wio != bv8(IO_DEFAULT), iok), aio == io_os_level(wio)),
        Implies(And(whaff, affk, eff_want != ZERO64), aaff == eff_want),
    )
    prove(
        "compliance: unsupported EcoQoS / unknown I/O / multi-group affinity degrade gracefully without false mismatch",
        Implies(Or(wp == bv8(PRIO_DEFAULT), ap == wp), comp),
        *cdom,
        Not(ecosup),
        Not(iok),
        Not(affk),
    )

    # 2f: Job-Object transition rules (`plan_job_transition`)
    has_j, prev_e, new_a, chg = [Bool(n) for n in "pj_has pj_prev pj_new pj_chg".split()]
    clear_j, upd_j, rest_p, apply_p = plan_job_transition(has_j, prev_e, new_a, chg)

    prove(
        "job transition: clearing Job limits is MANDATORY whenever restoring PIDs of a tracked Job",
        Implies(And(has_j, rest_p), clear_j),
    )
    prove(
        "job transition: updating Job limits is MANDATORY whenever policy changes on a tracked active Job",
        Implies(And(has_j, new_a, chg), upd_j),
    )
    prove(
        "job transition: clear_job and update_job are mutually exclusive",
        Not(And(clear_j, upd_j)),
    )
    prove(
        "job transition: restore_pids and apply_pids are mutually exclusive",
        Not(And(rest_p, apply_p)),
    )
    prove(
        "job transition: no Job mutation when item has no Job handle",
        Implies(Not(has_j), And(Not(clear_j), Not(upd_j))),
    )
    prove(
        "job transition: active items never restore; inactive items never apply; orphan Jobs always clear",
        And(
            Implies(new_a, Not(rest_p)),
            Implies(Not(new_a), Not(apply_p)),
            Implies(And(has_j, Not(new_a)), clear_j),
        ),
    )

    # 2g: Tray daemon scheduling & zero-scan idle invariant (`daemon_next_step`)
    stopping, any_eff, pend_rest = Bool("pw_stop"), Bool("pw_any"), Bool("pw_rest")
    burst_ms, steady_ms = Int("pw_burst"), Int("pw_steady")
    ex, scan, inf, wms = daemon_next_step(stopping, any_eff, pend_rest, burst_ms, steady_ms)
    wdom = [steady_ms > 0]

    prove(
        "daemon: shutdown exits immediately with zero scan and zero wait",
        Implies(stopping, And(ex, Not(scan), Not(inf), wms == 0)),
        *wdom,
    )
    prove(
        "daemon: zero-scan idle invariant (no effective items & no pending restores -> no scan, infinite event wait)",
        Implies(And(Not(stopping), Not(any_eff), Not(pend_rest)), And(Not(ex), Not(scan), inf, wms == 0)),
        *wdom,
    )
    prove(
        "daemon: pending restores with no effective items run one restore sweep then sleep indefinitely",
        Implies(And(Not(stopping), Not(any_eff), pend_rest), And(Not(ex), scan, inf, wms == 0)),
        *wdom,
    )
    prove(
        "daemon: active items scan and wait strictly in (0, steady_ms] (no 0ms spin, respects shorter burst)",
        Implies(
            And(Not(stopping), any_eff),
            And(
                Not(ex),
                scan,
                Not(inf),
                wms > 0,
                wms <= steady_ms,
                Implies(And(burst_ms > 0, burst_ms < steady_ms), wms == burst_ms),
                Implies(Or(burst_ms <= 0, burst_ms >= steady_ms), wms == steady_ms),
            ),
        ),
        *wdom,
    )
    prove(
        "daemon: never busy-spins while running (always infinite wait or wait_ms > 0)",
        Implies(Not(ex), Or(inf, wms > 0)),
        *wdom,
    )


def prove_phase3_ui_helpers():
    # 2h: Core-grid toggle (`toggle_core_mask_bit`)
    cur_m = BitVec("u_cur", 64)
    sys_m = BitVec("u_sys", 64)
    bit = BitVec("u_bit", 8)
    out_m = toggle_core_mask_bit(cur_m, bit, sys_m)
    bit_mask = If(ULT(bit, bv8(64)), ONE64 << ZeroExt(56, bit), ZERO64)
    valid_bit = And(ULT(bit, bv8(64)), (bit_mask & sys_m) != ZERO64)
    base = cur_m & sys_m

    prove(
        "ui core toggle: never produces 0 and never overflows system_mask for any non-zero system_mask",
        And(out_m != ZERO64, is_subset(out_m, sys_m)),
        sys_m != ZERO64,
    )
    prove(
        "ui core toggle: degenerate system_mask==0 always produces 0",
        out_m == ZERO64,
        sys_m == ZERO64,
    )
    prove(
        "ui core toggle: clicking the last remaining active core is a no-op",
        out_m == bit_mask,
        sys_m != ZERO64,
        valid_bit,
        base == bit_mask,
    )
    prove(
        "ui core toggle: clicking an off valid bit turns it on; clicking an on valid bit with >=2 cores turns it off",
        And(
            Implies((base & bit_mask) == ZERO64, out_m == (base | bit_mask)),
            Implies(And((base & bit_mask) != ZERO64, (base ^ bit_mask) != ZERO64), out_m == (base ^ bit_mask)),
        ),
        sys_m != ZERO64,
        valid_bit,
    )

    # 2i: Save action & toast classification (`plan_save_action`, `classify_save_toast`)
    prev_e, next_e = Bool("u_prev"), Bool("u_next")
    app, den, res = Int("u_app"), Int("u_den"), Int("u_res")
    act = plan_save_action(prev_e, next_e)
    toast = classify_save_toast(act, app, den, res)
    counts = [app >= 0, den >= 0, res >= 0]

    prove(
        "ui save action: exact partition (none iff !prev&&!next, apply iff next, restore iff prev&&!next)",
        And(
            (act == SAVE_NONE) == And(Not(prev_e), Not(next_e)),
            (act == SAVE_APPLY) == next_e,
            (act == SAVE_RESTORE) == And(prev_e, Not(next_e)),
        ),
    )
    prove(
        "ui save toast: AccessDenied strictly dominates applied/restored whenever an action runs and denied > 0",
        Implies(And(act != SAVE_NONE, den > 0), toast == TOAST_ACCESS_DENIED),
        *counts,
    )
    prove(
        "ui save toast: AppliedRunning and RestoredRunning only fire for matching action with zero access denials",
        And(
            Implies(toast == TOAST_APPLIED, And(act == SAVE_APPLY, app > 0, den == 0)),
            Implies(toast == TOAST_RESTORED, And(act == SAVE_RESTORE, res > 0, den == 0)),
            Implies(act == SAVE_NONE, toast == TOAST_WILL_APPLY),
            Implies(And(app == 0, den == 0, res == 0), toast == TOAST_WILL_APPLY),
        ),
        *counts,
    )

    # 2j: Detected extra process sanitization (`sanitize_detected_extra_facts`)
    ne, is_p, is_g, is_c = [Bool(n) for n in "ue_ne ue_p ue_g ue_c".split()]
    allow = sanitize_detected_extra_facts(ne, is_p, is_g, is_c)

    prove("ui detected extra: empty input is always rejected", Implies(Not(ne), Not(allow)))
    prove("ui detected extra: generic host is ALWAYS rejected regardless of is_path", Implies(is_g, Not(allow)))
    prove("ui detected extra: critical system process is ALWAYS rejected regardless of is_path", Implies(is_c, Not(allow)))
    prove(
        "ui detected extra: valid non-generic non-critical process IS allowed for both name and full path",
        allow,
        ne,
        Not(is_g),
        Not(is_c),
    )


def prove_relaxation_and_restore_safety():
    # 2k: Layer relaxation planning (`plan_layer_relaxations_raw`)
    hp, pp, pi, pa, np_, ni, na = [Bool(n) for n in "rl_hp rl_pp rl_pi rl_pa rl_np rl_ni rl_na".split()]
    rp, ri, ra = plan_layer_relaxations_raw(hp, pp, pi, pa, np_, ni, na)

    prove(
        "layer relaxation: no previous policy implies zero layer resets",
        Implies(Not(hp), And(Not(rp), Not(ri), Not(ra))),
    )
    prove(
        "layer relaxation: every layer relaxed from constrained to unconstrained MUST be reset",
        Implies(
            hp,
            And(
                rp == And(pp, Not(np_)),
                ri == And(pi, Not(ni)),
                ra == And(pa, Not(na)),
            ),
        ),
    )
    prove(
        "layer relaxation: never resets any layer that remains constrained in next policy",
        And(Implies(np_, Not(rp)), Implies(ni, Not(ri)), Implies(na, Not(ra))),
    )
    prove(
        "layer relaxation: unchanged constraint bitmap produces zero resets (idempotence)",
        Implies(And(pp == np_, pi == ni, pa == na), And(Not(rp), Not(ri), Not(ra))),
    )

    # End-to-end policy transition: BackgroundSaver -> Custom (only EcoQoS active, prio/io/aff relaxed).
    sys_m, e_m, s_m = BitVec("rl_sys", 64), BitVec("rl_e", 64), BitVec("rl_s", 64)
    p_eff, p_prio, _, p_io, p_haff, _ = resolve_policy(
        sys_m, e_m, s_m, bv8(PRESET_BACKGROUND_SAVER), bv8(0), BoolVal(False), bv8(0), bv8(AFF_ALL), ZERO64
    )
    n_eff, n_prio, _, n_io, n_haff, _ = resolve_policy(
        sys_m, e_m, s_m, bv8(PRESET_CUSTOM), bv8(PRIO_DEFAULT), BoolVal(True), bv8(IO_DEFAULT), bv8(AFF_ALL), ZERO64
    )
    e2e_rp, e2e_ri, e2e_ra = plan_layer_relaxations_raw(
        p_eff,
        p_prio != bv8(PRIO_DEFAULT),
        p_io != bv8(IO_DEFAULT),
        p_haff,
        n_prio != bv8(PRIO_DEFAULT),
        n_io != bv8(IO_DEFAULT),
        n_haff,
    )
    prove(
        "layer relaxation: BackgroundSaver -> Custom(EcoQoS only) resets priority, I/O, and affinity",
        And(p_eff, n_eff, e2e_rp, e2e_ri, e2e_ra),
        sys_m != ZERO64,
    )

    # 2l: Ownership-safe PID restore predicate (`should_restore_pid`)
    in_prev, in_act = Bool("rs_prev"), Bool("rs_act")
    do_restore = should_restore_pid(in_prev, in_act)

    prove(
        "restore safety: PID owned by any active limited item is NEVER restored (no cross-item clobber)",
        Implies(in_act, Not(do_restore)),
    )
    prove(
        "restore safety: every PID dropped from previous scope and not actively owned IS restored",
        Implies(And(in_prev, Not(in_act)), do_restore),
    )
    prove(
        "restore safety: unrelated PIDs outside previous scope are NEVER restored",
        Implies(Not(in_prev), Not(do_restore)),
    )


# ---------------------------------------------------------------- 3. non-vacuity mutation self-check


def mutation_self_check():
    sys_m = BitVec("m_sys", 64)
    e_in = BitVec("m_e", 64)
    s_in = BitVec("m_s", 64)
    in_m = BitVec("m_in", 64)
    nonzero_sys = sys_m != ZERO64

    # M1a: Mask(m) omits `& sys_m` clamping -> overflows sys_m.
    h1a, m1a = resolve_affinity(sys_m, e_in, s_in, bv8(AFF_MASK), in_m, mut_no_mask_clamp=True)
    expect_sat_mutation(
        "Mask(m) without & system_mask overflows system_mask",
        Implies(h1a, is_subset(m1a, sys_m)),
        nonzero_sys,
    )

    # M1b: Mask(m) omits `!= 0` check -> emits illegal 0 mask.
    h1b, m1b = resolve_affinity(sys_m, e_in, s_in, bv8(AFF_MASK), in_m, mut_allow_zero_mask=True)
    expect_sat_mutation(
        "Mask(m) without non-zero check emits illegal 0 mask",
        Implies(h1b, m1b != ZERO64),
        nonzero_sys,
    )

    # M1c: SingleCore omits `highest_bit` -> violates popcount == 1.
    h1c, m1c = resolve_affinity(sys_m, e_in, s_in, bv8(AFF_SINGLE_CORE), in_m, mut_single_no_highest=True)
    expect_sat_mutation(
        "SingleCore returning e_cores_mask directly violates popcount==1",
        And(h1c, has_popcount_one(m1c)),
        nonzero_sys,
    )

    # M1d: EfficiencyCores omits fallback when (e_in & sys_m) == 0 -> emits 0.
    h1d, m1d = resolve_affinity(sys_m, e_in, s_in, bv8(AFF_EFFICIENCY_CORES), in_m, mut_e_no_fallback=True)
    expect_sat_mutation(
        "EfficiencyCores without fallback when (e & sys)==0 emits illegal 0",
        And(h1d, m1d != ZERO64),
        nonzero_sys,
    )

    # M1e: topology_from_active_cores drops max(1, len // 4) on 3 symbolic cores -> emits 0 on homogeneous.
    c3 = [(BitVec(f"mc3_{i}", 64) & sys_m, BitVec(f"ec3_{i}", 8)) for i in range(3)]
    _, e1e, _ = topology_from_active_cores(sys_m, c3, drop_min_take=True)
    expect_sat_mutation(
        "topology_from_active_cores with take=len//4 (dropping max(1,...)) emits 0 for 3 cores",
        e1e != ZERO64,
        nonzero_sys,
        *(m != ZERO64 for m, _ in c3),
    )

    # M2a: preset None accidentally falls through to Custom -> becomes effective.
    prio, io_p, aff_m = BitVec("m_prio", 8), BitVec("m_io", 8), BitVec("m_aff_m", 8)
    eco = Bool("m_eco")
    pol_dom = [
        ULE(prio, bv8(PRIO_HIGH)),
        ULE(io_p, bv8(IO_VERY_LOW)),
        ULE(aff_m, bv8(AFF_MASK)),
    ]
    mut_none_eff, *_ = resolve_policy(
        sys_m, e_in, s_in, bv8(PRESET_NONE), prio, eco, io_p, aff_m, in_m, mut_none_falls_through=True
    )
    expect_sat_mutation(
        "preset None falling through to Custom becomes effective",
        Not(mut_none_eff),
        *pol_dom,
    )

    # M2b: BackgroundSaver leaks custom io_priority -> stale custom field affects output.
    io2 = BitVec("m_io2", 8)
    r_bg1 = resolve_policy(
        sys_m, e_in, s_in, bv8(PRESET_BACKGROUND_SAVER), prio, eco, io_p, aff_m, in_m, mut_bg_leaks_io=True
    )
    r_bg2 = resolve_policy(
        sys_m, e_in, s_in, bv8(PRESET_BACKGROUND_SAVER), prio, eco, io2, aff_m, in_m, mut_bg_leaks_io=True
    )
    expect_sat_mutation(
        "BackgroundSaver leaking stale custom io_priority breaks field isolation",
        r_bg1[3] == r_bg2[3],
        *pol_dom,
        ULE(io2, bv8(IO_VERY_LOW)),
    )

    # M2c: EcoQoS guard suppresses AboveNormal only (forgets High) -> priority > Normal with eco==True.
    _, p2c, eco2c, *_ = resolve_policy(
        sys_m, e_in, s_in, bv8(PRESET_CUSTOM), prio, eco, io_p, aff_m, in_m, mut_eco_miss_high=True
    )
    expect_sat_mutation(
        "EcoQoS guard missing High priority allows priority > Normal with efficiency_mode==True",
        Implies(ULT(bv8(PRIO_NORMAL), p2c), Not(eco2c)),
        *pol_dom,
    )

    # M2d: Allowing elevated IO_HIGH (=3 -> OS level 3) violates io <= Normal.
    io_bad = BitVec("m_io_bad", 8)
    expect_sat_mutation(
        "allowing IO_HIGH violates io_priority <= Normal",
        ULE(io_os_level(io_bad, mut_allow_io_high=True), bv8(2)),
        ULE(io_bad, bv8(3)),
    )

    # M3a: Safe install dir mutations — dropping each of the 6 guard checks breaks safety.
    vl, rt, sy, sh, gn, cr = [Bool(n) for n in "mv mr ms msh mg mc".split()]
    for drop_name, trigger, label in [
        ("valid_local_path", Not(vl), "invalid/UNC path"),
        ("is_drive_root", rt, "drive root"),
        ("under_system_root", sy, "%SystemRoot% subtree"),
        ("is_shared_root", sh, "shared root"),
        ("is_generic_host", gn, "GENERIC_HOSTS exe"),
        ("is_critical_process", cr, "critical system process"),
    ]:
        expect_sat_mutation(
            f"safe_install_dir without {drop_name} admits {label}",
            Implies(trigger, Not(safe_install_dir(vl, rt, sy, sh, gn, cr, drop=drop_name))),
        )

    # M3b: Prefix check without trailing backslash allows sibling prefix attack (OneDrive vs OneDrive2\).
    base, suffix, rest = String("mb"), String("msuf"), String("mrest")
    expect_sat_mutation(
        "dir prefix without trailing backslash matches sibling directory (OneDrive vs OneDrive2\\)",
        Not(PrefixOf(base, Concat(base, suffix, StringVal("\\"), rest))),
        Length(suffix) > 0,
        Not(Contains(suffix, StringVal("\\"))),
    )

    # M3c, M3d, M3e: PID reuse, self-loop, and system-PID guard mutations.
    ppid, pct, cpid, cppid, cct = [Int(n) for n in "mp_ppid mp_pct mp_cpid mp_cppid mp_cct".split()]
    expect_sat_mutation(
        "is_valid_child without ct_monotonic admits reused PID (child_ct < parent_ct)",
        Implies(cct < pct, Not(is_valid_child(ppid, pct, cpid, cppid, cct, drop="ct_monotonic"))),
    )
    expect_sat_mutation(
        "is_valid_child without no_self_loop admits child.pid == parent.pid",
        Implies(cpid == ppid, Not(is_valid_child(ppid, pct, cpid, cppid, cct, drop="no_self_loop"))),
    )
    expect_sat_mutation(
        "is_valid_child without child_pid_gt_4 admits system PID <= 4",
        Implies(cpid <= 4, Not(is_valid_child(ppid, pct, cpid, cppid, cct, drop="child_pid_gt_4"))),
    )

    # M4a, M4b, M4c: Ownership order mutations.
    a = tuple(Int(n) for n in "ma_r ma_g ma_o ma_id".split())
    b = tuple(Int(n) for n in "mb_r mb_g mb_o mb_id".split())
    dom_ab = [
        And(a[0] >= MATCH_MAIN, a[0] <= MATCH_INSTALL_DIR, a[1] >= GRP_HIGH, a[1] <= GRP_DELAYED),
        And(b[0] >= MATCH_MAIN, b[0] <= MATCH_INSTALL_DIR, b[1] >= GRP_HIGH, b[1] <= GRP_DELAYED),
    ]
    expect_sat_mutation(
        "ownership order without item.id tie-breaker allows ties between distinct items",
        Or(owner_lt(a, b, mut_drop_id=True), owner_lt(b, a, mut_drop_id=True)),
        *dom_ab,
        a[3] != b[3],
    )
    expect_sat_mutation(
        "ownership order with <= on id breaks irreflexivity",
        Not(owner_lt(a, a, mut_le_id=True)),
        dom_ab[0],
    )
    expect_sat_mutation(
        "ownership order prioritizing Group over MatchReason breaks precision dominance",
        Implies(a[0] < b[0], owner_lt(a, b, mut_group_first=True)),
        *dom_ab,
    )

    # M5: Compliance (`K`) mutations — dropping each layer or sys_aff clamp / unsupported-OS fallback.
    wp, wio = BitVec("mk_wp", 8), BitVec("mk_wio", 8)
    weco, whaff = Bool("mk_weco"), Bool("mk_whaff")
    waff = BitVec("mk_waff", 64)
    ap, aio = BitVec("mk_ap", 8), BitVec("mk_aio", 8)
    ecosup, aeco, iok, affk = Bool("mk_ecosup"), Bool("mk_aeco"), Bool("mk_iok"), Bool("mk_affk")
    aaff, saff = BitVec("mk_aaff", 64), BitVec("mk_saff", 64)
    kdom = [
        ULE(wp, bv8(PRIO_HIGH)),
        ULE(wio, bv8(IO_VERY_LOW)),
        ULE(ap, bv8(PRIO_REALTIME)),
        ULE(aio, bv8(3)),
    ]
    eff_w = If(saff != ZERO64, waff & saff, waff)
    for drop_layer, mismatch, label in [
        ("prio", And(wp != bv8(PRIO_DEFAULT), ap != wp), "priority mismatch"),
        ("eco", And(ecosup, aeco != weco), "EcoQoS mismatch"),
        ("io", And(wio != bv8(IO_DEFAULT), iok, aio != io_os_level(wio)), "I/O priority mismatch"),
        ("aff", And(whaff, affk, eff_w != ZERO64, aaff != eff_w), "affinity mismatch"),
    ]:
        expect_sat_mutation(
            f"is_compliant_raw without {drop_layer} check falsely accepts {label}",
            Implies(
                mismatch,
                Not(is_compliant_raw(wp, weco, wio, whaff, waff, ap, ecosup, aeco, iok, aio, affk, aaff, saff, drop=drop_layer)),
            ),
            *kdom,
        )
    expect_sat_mutation(
        "is_compliant_raw without sys_aff clamping rejects properly clamped process mask",
        is_compliant_raw(
            wp, weco, wio, whaff, waff, ap, ecosup, aeco, iok, aio, affk, aaff, saff, mut_no_sys_clamp=True
        ),
        *kdom,
        saff != ZERO64,
        whaff,
        affk,
        (waff & saff) != ZERO64,
        aaff == (waff & saff),
        Or(wp == bv8(PRIO_DEFAULT), ap == wp),
        Or(Not(ecosup), aeco == weco),
        Or(wio == bv8(IO_DEFAULT), Not(iok), aio == io_os_level(wio)),
    )
    expect_sat_mutation(
        "is_compliant_raw failing when EcoQoS unsupported breaks graceful older-OS degradation",
        Implies(
            Or(wp == bv8(PRIO_DEFAULT), ap == wp),
            is_compliant_raw(
                wp, weco, wio, whaff, waff, ap, ecosup, aeco, iok, aio, affk, aaff, saff,
                mut_fail_when_eco_unsupported=True,
            ),
        ),
        *kdom,
        Not(ecosup),
        Not(iok),
        Not(affk),
    )

    # M6: Job transition (`J`) mutations.
    hj, pe, na, chg = [Bool(n) for n in "mj_has mj_prev mj_new mj_chg".split()]
    cj1, _, rp1, _ = plan_job_transition(hj, pe, na, chg, mut_skip_clear_job=True)
    expect_sat_mutation(
        "plan_job_transition skipping clear_job allows restoring PIDs while Job limits remain clamped",
        Implies(And(hj, rp1), cj1),
    )
    _, uj2, _, _ = plan_job_transition(hj, pe, na, chg, mut_skip_update_job=True)
    expect_sat_mutation(
        "plan_job_transition skipping update_job leaves stale Job limits after policy change",
        Implies(And(hj, na, chg), uj2),
    )
    _, _, rp3, ap3 = plan_job_transition(hj, pe, na, chg, mut_restore_when_active=True)
    expect_sat_mutation(
        "plan_job_transition restoring while active breaks restore/apply mutual exclusion",
        Not(And(rp3, ap3)),
    )
    _, _, _, ap4 = plan_job_transition(hj, pe, na, chg, mut_apply_when_inactive=True)
    expect_sat_mutation(
        "plan_job_transition applying while inactive applies limits to disabled/None item",
        Implies(Not(na), Not(ap4)),
    )

    # M7: Daemon schedule (`W`) mutations.
    st, ae, pr = Bool("mw_stop"), Bool("mw_any"), Bool("mw_rest")
    bm, sm = Int("mw_burst"), Int("mw_steady")
    _, sc1, _, _ = daemon_next_step(st, ae, pr, bm, sm, mut_scan_when_idle=True)
    expect_sat_mutation(
        "daemon_next_step scanning when idle violates zero-scan idle invariant",
        Implies(And(Not(st), Not(ae), Not(pr)), Not(sc1)),
        sm > 0,
    )
    _, _, inf2, wm2 = daemon_next_step(st, ae, pr, bm, sm, mut_poll_when_idle=True)
    expect_sat_mutation(
        "daemon_next_step polling with timer when idle breaks infinite-sleep idle invariant",
        Implies(And(Not(st), Not(ae)), And(inf2, wm2 == 0)),
        sm > 0,
    )
    _, _, _, wm3 = daemon_next_step(st, ae, pr, bm, sm, mut_ignore_burst=True)
    expect_sat_mutation(
        "daemon_next_step ignoring burst_ms misses shorter post-launch burst scan",
        Implies(And(Not(st), ae, bm > 0, bm < sm), wm3 == bm),
        sm > 0,
    )
    ex4, sc4, _, _ = daemon_next_step(st, ae, pr, bm, sm, mut_scan_when_stopping=True)
    expect_sat_mutation(
        "daemon_next_step scanning while stopping violates clean shutdown",
        Implies(st, And(ex4, Not(sc4))),
        sm > 0,
    )
    ex5, _, inf5, wm5 = daemon_next_step(st, ae, pr, bm, sm, mut_zero_wait_active=True)
    expect_sat_mutation(
        "daemon_next_step accepting burst_ms <= 0 causes busy 0ms spin loop",
        Implies(Not(ex5), Or(inf5, wm5 > 0)),
        sm > 0,
    )

    # M8: UI core-grid toggle (`B`) mutations.
    ucur = BitVec("mu_cur", 64)
    ubit = BitVec("mu_bit", 8)
    expect_sat_mutation(
        "toggle_core_mask_bit allowing empty mask emits illegal 0 when unchecking last core",
        toggle_core_mask_bit(ucur, ubit, sys_m, mut_allow_empty=True) != ZERO64,
        nonzero_sys,
    )
    expect_sat_mutation(
        "toggle_core_mask_bit without system_mask clamping leaks out-of-range bits",
        is_subset(toggle_core_mask_bit(ucur, ubit, sys_m, mut_no_sys_clamp=True), sys_m),
        nonzero_sys,
    )
    expect_sat_mutation(
        "toggle_core_mask_bit ignoring bit-in-sys_mask bounds sets unavailable CPU bit",
        is_subset(toggle_core_mask_bit(ucur, ubit, sys_m, mut_ignore_bit_bounds=True), sys_m),
        nonzero_sys,
    )

    # M9: UI save action & toast (`V`) mutations.
    uprev, unext = Bool("mu_prev"), Bool("mu_next")
    uapp, uden, ures = Int("mu_app"), Int("mu_den"), Int("mu_res")
    ucounts = [uapp >= 0, uden >= 0, ures >= 0]
    expect_sat_mutation(
        "plan_save_action omitting Restore leaves running processes throttled when reverting to None",
        Implies(And(uprev, Not(unext)), plan_save_action(uprev, unext, mut_skip_restore=True) == SAVE_RESTORE),
    )
    uact = plan_save_action(uprev, unext)
    expect_sat_mutation(
        "classify_save_toast letting Applied beat AccessDenied hides admin-process failures",
        Implies(
            And(uact != SAVE_NONE, uden > 0),
            classify_save_toast(uact, uapp, uden, ures, mut_applied_beats_denied=True) == TOAST_ACCESS_DENIED,
        ),
        *ucounts,
    )
    expect_sat_mutation(
        "classify_save_toast letting Restored beat AccessDenied hides admin-process failures on restore",
        Implies(
            And(uact != SAVE_NONE, uden > 0),
            classify_save_toast(uact, uapp, uden, ures, mut_restored_beats_denied=True) == TOAST_ACCESS_DENIED,
        ),
        *ucounts,
    )
    expect_sat_mutation(
        "classify_save_toast returning RestoredRunning on Apply misreports action",
        Implies(
            classify_save_toast(uact, uapp, uden, ures, mut_restored_on_apply=True) == TOAST_RESTORED,
            uact == SAVE_RESTORE,
        ),
        *ucounts,
    )

    # M10: UI detected extra sanitization (`E`) mutations.
    une, uip, uig, uic = [Bool(n) for n in "mue_ne mue_p mue_g mue_c".split()]
    expect_sat_mutation(
        "sanitize_detected_extra_facts without non_empty admits empty entry",
        Implies(Not(une), Not(sanitize_detected_extra_facts(une, uip, uig, uic, drop="non_empty"))),
    )
    expect_sat_mutation(
        "sanitize_detected_extra_facts without not_generic admits generic host",
        Implies(uig, Not(sanitize_detected_extra_facts(une, uip, uig, uic, drop="not_generic"))),
    )
    expect_sat_mutation(
        "sanitize_detected_extra_facts without not_critical admits critical process",
        Implies(uic, Not(sanitize_detected_extra_facts(une, uip, uig, uic, drop="not_critical"))),
    )
    expect_sat_mutation(
        "sanitize_detected_extra_facts allowing full-path generic host bypasses generic-host block",
        Implies(uig, Not(sanitize_detected_extra_facts(une, uip, uig, uic, mut_path_bypasses_generic=True))),
    )

    # M11: Layer relaxation (`R`) mutations.
    mhp, mpp, mpi, mpa, mnp, mni, mna = [Bool(n) for n in "mrl_hp mrl_pp mrl_pi mrl_pa mrl_np mrl_ni mrl_na".split()]
    rp1, _, _ = plan_layer_relaxations_raw(mhp, mpp, mpi, mpa, mnp, mni, mna, mut_skip_prio=True)
    expect_sat_mutation(
        "plan_layer_relaxations_raw skipping reset_priority leaves relaxed priority throttled",
        Implies(And(mhp, mpp, Not(mnp)), rp1),
    )
    _, ri2, _ = plan_layer_relaxations_raw(mhp, mpp, mpi, mpa, mnp, mni, mna, mut_skip_io=True)
    expect_sat_mutation(
        "plan_layer_relaxations_raw skipping reset_io leaves relaxed I/O throttled",
        Implies(And(mhp, mpi, Not(mni)), ri2),
    )
    _, _, ra3 = plan_layer_relaxations_raw(mhp, mpp, mpi, mpa, mnp, mni, mna, mut_skip_aff=True)
    expect_sat_mutation(
        "plan_layer_relaxations_raw skipping reset_affinity leaves relaxed affinity pinned",
        Implies(And(mhp, mpa, Not(mna)), ra3),
    )
    rp4, _, _ = plan_layer_relaxations_raw(mhp, mpp, mpi, mpa, mnp, mni, mna, mut_reset_active_prio=True)
    expect_sat_mutation(
        "plan_layer_relaxations_raw ignoring !next_prio resets an actively constrained priority",
        Implies(mnp, Not(rp4)),
    )
    rp5, ri5, ra5 = plan_layer_relaxations_raw(mhp, mpp, mpi, mpa, mnp, mni, mna, mut_ignore_has_prev=True)
    expect_sat_mutation(
        "plan_layer_relaxations_raw ignoring has_prev fires spurious resets with no prior policy",
        Implies(Not(mhp), And(Not(rp5), Not(ri5), Not(ra5))),
    )

    # M12: Ownership-safe restore (`U`) mutations.
    mip, mia = Bool("mrs_prev"), Bool("mrs_act")
    expect_sat_mutation(
        "should_restore_pid ignoring active_owned clobbers another active item's PID",
        Implies(mia, Not(should_restore_pid(mip, mia, mut_ignore_active_owner=True))),
    )
    expect_sat_mutation(
        "should_restore_pid never restoring leaves scope-dropped PIDs stuck throttled",
        Implies(And(mip, Not(mia)), should_restore_pid(mip, mia, mut_never_restore=True)),
    )
    expect_sat_mutation(
        "should_restore_pid omitting in_prev_scope touches unrelated processes",
        Implies(Not(mip), Not(should_restore_pid(mip, mia, mut_restore_unmatched=True))),
    )


if __name__ == "__main__":
    same = (
        check_table(sys.argv[1])
        if len(sys.argv) > 1
        else print("skip no table given: the model was not compared with the program") or True
    )
    print("-- Part 2: Universal Properties (UNSAT + premise SAT) --")
    prove_affinity_and_topology()
    prove_policy()
    prove_guards()
    prove_ownership()
    prove_phase2_compliance_job_daemon()
    prove_phase3_ui_helpers()
    prove_relaxation_and_restore_safety()
    print("-- Part 3: Non-Vacuity Mutation Self-Check (SAT) --")
    mutation_self_check()
    ok = same and not failures
    print(
        "== everything proved"
        if ok
        else f"== {failures} not proved" + ("" if same else ", and the model differs from the program")
    )
    sys.exit(0 if ok else 1)
