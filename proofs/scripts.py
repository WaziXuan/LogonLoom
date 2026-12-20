"""Proofs about the script monitor (src/scripts.rs), with Z3.

    logonloom --selftest table > table.txt
    python proofs/scripts.py table.txt          (needs: pip install z3-solver)

Two parts:
 1. The model below says the same as the program: every line of the table is what the real Rust function
    returned. `step` is covered completely (it has finitely many inputs); `judge` for every combination of
    its yes/no facts with times on and around every limit.
 2. The properties hold for the model with any times and after any history, not only for the tested cases.
"""
import sys
from z3 import And, BitVec, BitVecVal, Bool, BoolVal, If, Implies, Int, IntVal, Not, Or, Solver, UGE, ULE, is_true, sat, simplify, substitute, unsat

UNKNOWN, RUNNING, NEVER, OK, UP, STALE, STOPPED, FAILED, OFF, GONE = range(10)
NAMES = "Unknown Running Never Ok Up Stale Stopped Failed Off Gone".split()
NONE = -1
CATCH_UP, SURE, CALM = 7200, 2, 10

# ---------------------------------------------------------------- the model

missing, known, enabled, running, ran, code_failed, log_failed, resident = FACTS = [
    Bool(n) for n in "missing known enabled running ran code_failed log_failed resident".split()]
limit, age, awake = TIMES = [Int(n) for n in "limit age awake".split()]


def smaller(a, b):
    return If(a < b, a, b)


judge = If(missing, GONE,
        If(Not(known), UNKNOWN,
        If(Not(enabled), OFF,
        If(Or(And(log_failed, Or(Not(running), resident)), And(code_failed, Not(running))), FAILED,
        If(And(resident, Not(running)), STOPPED,
        If(And(limit > 0, age > limit, awake >= smaller(limit, CATCH_UP)), STALE,
        If(resident, UP, If(running, RUNNING, If(ran, OK, IntVal(NEVER))))))))))


def step(mem, s, settled):
    """(last, n, told), state -> new memory, tell"""
    last, n, told = mem
    skip = Or(s == UNKNOWN, s == RUNNING)
    n2 = If(last == s, smaller(n + 1, CALM), 1)
    bad = s >= STALE
    news = And(bad, n2 >= SURE, s > told, Or(settled, s >= OFF))
    told2 = If(news, s, If(And(Not(bad), n2 >= CALM), NONE, told))
    return (If(skip, last, s), If(skip, n, n2), If(skip, told, told2)), And(Not(skip), news)


code = BitVec("code", 32)
# Task Scheduler's own "nothing went wrong" codes: ready, running, disabled, has not run, no more runs, not
# scheduled, no triggers, event trigger, queued. 0x41306 in between is "terminated".
informational = Or(And(UGE(code, 0x41300), ULE(code, 0x41308), code != 0x41306), code == 0x41325)
is_failure = Not(Or(code == 0, informational, code == 0x8004131F))

# ---------------------------------------------------------------- 1. model = program

L, N, T, S = [Int(n) for n in "L N T S".split()]
SETTLED = Bool("settled")


def check_table(path):
    step_expr = step((L, N, T), S, SETTLED)
    done, wrong, flags = {"J": 0, "S": 0, "C": 0}, [], {}
    for line in open(path, encoding="utf-8-sig"):
        k, *v = line.split()
        v = [int(x) for x in v]
        if k == "J":
            # The facts first, once for each combination: much faster.
            e = flags.get(v[0])
            if e is None:
                e = flags[v[0]] = simplify(substitute(judge, *[(f, BoolVal(bool(v[0] >> i & 1))) for i, f in enumerate(FACTS)]))
            got = [simplify(substitute(e, *[(t, IntVal(x)) for t, x in zip(TIMES, v[1:4])])).as_long()]
            want = v[4:]
        elif k == "S":
            sub = [(L, IntVal(v[0])), (N, IntVal(v[1])), (T, IntVal(v[2])), (S, IntVal(v[3])), (SETTLED, BoolVal(bool(v[4])))]
            (a, b, c), tell = step_expr
            got = [simplify(substitute(x, *sub)).as_long() for x in (a, b, c)] + [int(is_true(simplify(substitute(tell, *sub))))]
            want = v[5:]
        else:
            got = [int(is_true(simplify(substitute(is_failure, (code, BitVecVal(v[0], 32))))))]
            want = v[1:]
        done[k] += 1
        if got != want:
            wrong.append(f"{line.strip()}   the model says {got}")
    ok = not wrong and all(done.values())
    print(f"{'ok  ' if ok else 'FAIL'} the model and the program agree: judge {done['J']}, step {done['S']}, result codes {done['C']} cases")
    for w in wrong[:10]:
        print("      ", w)
    return ok


# ---------------------------------------------------------------- 2. properties

failures = 0


def prove(name, claim, *given):
    global failures
    s = Solver()
    s.set("timeout", 120_000)
    s.add(*given, Not(claim))
    r = s.check()
    if r == unsat:
        # A claim about nothing would hold too: the premises must be possible.
        c = Solver()
        c.add(*given)
        if c.check() == sat:
            print("ok  ", name)
            return
        print("FAIL", name, "- the premises contradict each other")
    else:
        print("FAIL", name, "-", s.model() if r == sat else "not decided")
    failures += 1


def judged():
    time = [limit >= 0, age >= 0, awake >= 0]
    good = Or(judge == OK, judge == UP, judge == RUNNING, judge == NEVER)
    prove("every situation has exactly one known state", And(judge >= UNKNOWN, judge <= GONE), *time)
    prove("what has disappeared is always reported, and nothing else is called missing", (judge == GONE) == missing, *time)
    prove("what cannot be read is never called missing, failed or fine", Implies(And(Not(known), Not(missing)), judge == UNKNOWN), *time)
    prove("switched off is seen whatever else is wrong", Implies(And(known, Not(missing), Not(enabled)), judge == OFF), *time)
    prove("a task result never makes a running script fail", Implies(And(running, Not(log_failed)), judge != FAILED), *time)
    prove("a script meant to keep running never looks fine when it has stopped", Implies(good, Not(And(resident, Not(running)))), *time)
    prove("fine means: there, on, and no failure on record", Implies(Or(judge == OK, judge == UP), And(Not(missing), known, enabled, Not(log_failed), Or(running, Not(code_failed)))), *time)
    prove("overdue only when a limit is set and passed", Implies(judge == STALE, And(limit > 0, age > limit)), *time)
    prove("no overdue alarm right after sign-in or waking up", Implies(awake < smaller(limit, CATCH_UP), judge != STALE), *time)
    prove("but at most two hours later it comes", Implies(And(limit > 0, age > limit, awake >= CATCH_UP), Not(good)), *time)
    d = Int("d")
    later = substitute(judge, (age, age + d), (awake, awake + d))
    prove("waiting alone never makes a problem disappear", Implies(judge >= STALE, later == judge), *time, d >= 0)


def told_once():
    mem = (L, N, T)
    # Every memory the program can have. Proved to be kept by every step, starting from an empty one.
    def possible(m):
        last, n, told = m
        return And(Or(last == NONE, And(last >= NEVER, last <= GONE)), n >= 0, n <= CALM, (last == NONE) == (n == 0), Or(told == NONE, And(told >= STALE, told <= GONE)))
    state = And(S >= UNKNOWN, S <= GONE)
    ok = [possible(mem), state]
    m1, tell = step(mem, S, SETTLED)
    prove("the memory stays well formed", possible(m1), *ok)
    prove("and starts well formed", possible((IntVal(NONE), IntVal(0), IntVal(NONE))))
    prove("only problems are reported", Implies(tell, S >= STALE), *ok)
    prove("never at first sight: a file being replaced is no news", Implies(L != S, Not(tell)), *ok)
    prove("nothing but missing or switched off is reported right after sign-in", Implies(And(tell, Not(SETTLED)), S >= OFF), *ok)
    prove("reported only if worse than what was told before", Implies(tell, And(S > T, m1[2] == S)), *ok)
    prove("what was told is forgotten only after ten good looks in a row", Implies(m1[2] < T, And(S < STALE, L == S, m1[1] == CALM)), *ok)
    prove("a look that says nothing changes nothing", Implies(Or(S == UNKNOWN, S == RUNNING), And(m1[0] == L, m1[1] == N, m1[2] == T, Not(tell))), *ok)
    # No problem is ever swallowed: after two looks at it the user knows of it, or of something worse.
    m2, tell2 = step(m1, S, SETTLED)
    prove("a problem seen twice in a row has been reported", Implies(And(S >= STALE, SETTLED), m2[2] >= S), *ok)
    # The job that fails every five minutes: Failed, Running, Failed, Unknown, ... for ever.
    calm = And(T >= S, Or(S == FAILED, S == RUNNING, S == UNKNOWN, S == STALE, S == STOPPED))
    prove("something that keeps failing is reported once, however long it goes on (one step of the induction)", Implies(And(T >= FAILED, calm), And(Not(tell), m1[2] == T)), *ok)
    prove("so without getting well there are at most five reports: each one is worse than the last", Implies(And(tell, T != NONE), And(S > T, T >= STALE, S <= GONE)), *ok)
    # Short good spells in between, up to nine looks, do not start it over.
    m, quiet = mem, []
    for i in range(CALM - 1):
        s = Int(f"s{i}")
        quiet += [Or(s == OK, s == UP, s == NEVER, s == RUNNING, s == UNKNOWN)]
        m, _ = step(m, s, SETTLED)
    prove("nine good looks or fewer after a problem do not make the same problem news", m[2] == T, *ok, L >= STALE, *quiet)
    m = mem
    for i in range(CALM):
        m, _ = step(m, IntVal(OK), SETTLED)
    prove("ten good looks do, so the next failure is reported again", m[2] == NONE, *ok)


def codes():
    prove("no information code of Task Scheduler counts as a failure", Implies(informational, Not(is_failure)))
    prove("every other code that is not 0 does, except 'already running'", Implies(And(code != 0, Not(informational), code != 0x8004131F), is_failure))


if __name__ == "__main__":
    same = check_table(sys.argv[1]) if len(sys.argv) > 1 else print("skip no table given: the model was not compared with the program") or True
    judged()
    told_once()
    codes()
    print("== everything proved" if same and not failures else f"== {failures} not proved" + ("" if same else ", and the model differs from the program"))
    sys.exit(0 if same and not failures else 1)
