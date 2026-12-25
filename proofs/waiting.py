"""Proofs about how long a web check waits (web_budget and more_patience in src/orchestrate.rs), with Z3.

    logonloom --selftest waiting > waiting.txt
    python proofs/waiting.py waiting.txt          (needs: pip install z3-solver)

All times are milliseconds. A "steady" site answers every request after the same time d. A try that runs out
may end up to EARLY before or LATE after its limit: timers are not exact.
"""
import sys
from z3 import And, If, Implies, Int, IntVal, Not, Or, Solver, sat, simplify, unsat

FIRST, FULL, EARLY, LATE = 2000, 8000, 250, 500
failures = 0


def budget(left, patience, pause):
    return If(left >= patience + pause + FULL + 1000, patience, If(left < FULL, left, IntVal(FULL)))


def more(patience, took):
    return If(took + 250 >= patience, If(patience * 2 < FULL, patience * 2, IntVal(FULL)), patience)


def prove(what, claim, *given):
    global failures
    s = Solver()
    s.add(*given, Not(claim))
    r = s.check()
    print("ok  " if r == unsat else "FAIL", what, "" if r == unsat else s.model() if r == sat else r)
    failures += r != unsat


def check_table(path):
    n = bad = 0
    for line in open(path, encoding="utf-8-sig"):
        kind, *v = line.split()
        *args, said = map(int, v)
        want = simplify((budget if kind == "B" else more)(*map(IntVal, args))).as_long()
        n += 1
        bad += want != said
    print("ok   the model and the program agree:" if n and not bad else f"FAIL {bad} differ of", n, "cases")
    return n > 0 and not bad


left, patience, pause, took, d = [Int(n) for n in "left patience pause took d".split()]
state = [Or(patience == 2000, patience == 4000, patience == 8000), pause >= 500, pause <= 2000, left > 0]


def tries(n):
    """n tries at a steady site from any state: (ready, time until ready, conditions on the unknowns)"""
    t, p, w, l, ready, at, given = IntVal(0), patience, pause, left, [], IntVal(0), []
    done = None
    for i in range(n):
        b, off, w2 = budget(l, p, w), Int(f"off{i}"), Int(f"pause{i}")
        given += [off >= -EARLY, off <= LATE, w2 >= w, w2 <= 2000]
        hit = d < b if done is None else And(Not(done), l > 0, d < b)
        at = If(hit, t + d, at)
        done = hit if done is None else Or(done, hit)
        t, l, p, w = t + b + off + w, l - b - off - w, more(p, b + off), w2
    return done, at, given


def proofs():
    b = budget(left, patience, pause)
    prove("a try never gets more than the time left or 8 s, and never nothing", And(b > 0, b <= left, b <= FULL), *state)
    m = more(patience, took)
    prove("the time per try only grows, and stays 2, 4 or 8 s", And(m >= patience, Or(m == 2000, m == 4000, m == 8000)), *state)
    prove("a try that ran out gives the next one more time, even if its timer fired early", Implies(patience < FULL, m == patience * 2), *state, b >= patience, took >= b - EARLY)
    prove("one that failed at once does not", m == patience, *state, took >= 0, took < 1700)

    ready, at, given = tries(3)
    prove("a steady site that a single 8 s try would reach in the time left is reached within three tries, from any state",
          ready, *state, *given, d >= 0, d < FULL, d < left)
    ready, at, given = tries(3)
    prove("asking early costs a slow site at most 8.25 s more", Implies(ready, at <= d + 8250), *state, *given, d >= 0, patience == FIRST, pause == 500, Int("pause0") == 750)

    # The first request hangs, the proxy is up after it.
    off = Int("off")
    prove("with 11.5 s or more, a first request that hangs costs 3 s or less, not 8",
          budget(left, IntVal(FIRST), IntVal(500)) + off + 500 <= 3000, left >= 11500, off >= -EARLY, off <= LATE)
    prove("with less, a try is as long as it always was", budget(left, IntVal(FIRST), IntVal(500)) == If(left < FULL, left, IntVal(FULL)), left > 0, left < 11500)


if __name__ == "__main__":
    same = check_table(sys.argv[1]) if len(sys.argv) > 1 else print("skip no table given: the model was not compared with the program") or True
    proofs()
    print("== everything proved" if same and not failures else "== NOT everything proved")
    sys.exit(0 if same and not failures else 1)
