# Stone On SWE-bench: What The Milestone Found

Period: 2026-11-08 to 2026-11-25. The trial-by-trial record, with every
table, is in `STONE_LANGUAGE_CONTROL_DESIGN.md` (sections 5.9 to 5.15 and
11.3 to 11.6). This page is the summary.

## The question

An agent harness is a program that leaves the decisions on open problems
to a model, and is there to make those decisions better informed and to
stop wrong or unsafe ones. The milestone asked whether Stone, as the
language that harness is written in, helps a model resolve real GitHub
issues. The bet was that typed model answers, checked hand-offs, test
results the program can read, and checks before a program runs would help
most where models are weakest.

The plan behind most trials was "author once, run cheap": a model writes
one generic workflow for resolving issues, and a cheaper model runs that
workflow on every task.

## Setup

- **Tasks.** 13 SWE-bench Verified issues (astropy, django, matplotlib,
  pytest, scikit-learn, sphinx, sympy, xarray), graded by the SWE-bench
  harness on its hidden tests.
- **Execution.** Every command runs in the task's container through the
  Waymark Gateway. The Gateway, containers and grading were the same in
  every trial.
- **Models.**
  - Qwen 3.8 flash: a small local model, free to run, used for most
    trials.
  - Haiku 5.5 and gpt-6-luna: stronger paid models, used for
    cross-checks.
- **Budget.** 60 model calls per task.

## What was built for it

Each item was built because a trial showed models slipping there.

- **Typed model answers.** `model.ask(output=Record)` checks each answer
  against the type and sends a wrong one back with the problem named.
  `output=str` returns plain text, so a file or patch needs no JSON
  escaping. A `dict` answer is taken as the object itself. An answer cut
  off at the output limit raises an error instead of returning as
  complete.
- **Named inputs and `excerpt()`.** Data goes to a model call as named
  inputs. Long text is cut with markers that show what was left out, and
  `around=` keeps the functions named in it.
- **Test results the program can read.** `run_tests` returns a `TestRun`
  record: passed and failed tests, and whether the run completed. Tests
  that could not even load are listed in `not_run_tests`, and a run with
  nothing but those does not count as complete.
- **Staged workflows.** Each stage has a goal, a typed output, and a
  `validate=` gate. A stage can go back to an earlier one (`on_fail=`) and
  hands typed records to later stages.
- **Before-run warnings.** These flag drafts that would fail on every task:
  - a stage check that can never pass;
  - a text answer parsed as JSON;
  - an edit whose old text comes from a model that was never shown the
    file;
  - a variable that hides a builtin the same code calls;
  - an `excerpt()` that keeps every definition;
  - model evidence that is never read.

## Results

| Arm (Qwen unless noted) | Solved | Notes |
|---|---|---|
| Workflows written by Qwen, as written (e30/e33 A) | 15-18 / 130 | ten drafts × 13 tasks |
| Same drafts, Qwen picks which functions to show (e33 B) | 27 / 130 | best workflow result; p≈0.004 against A |
| Same drafts, the reference fix's own lines shown (e34) | 30 / 130 | a ceiling for choosing what to show |
| Same drafts run by Haiku 5.5 (e35, A / B) | 28 / 30 of 130 | |
| Same drafts run by gpt-6-luna (e35, A / B) | 21 / 25 of 130 | |
| New Qwen drafts with warnings in repair (e36) | 8 / 130 | 22 runs crashed on new slips |
| Same writer, two slips fixed in the runtime (e37) | 7 / 130 | crashes 22 → 8 |
| Same writer, plus one trial run fed back (e38) | 14 / 130 | drafts solving nothing: 5 → 1 |
| e38 drafts, failing-test gate turned into advice (e40) | 15 / 130 | no change |
| **Plain command loop, no workflow (e39)** | **26 / 65 (40%)** | p≈0.006 against e33 B |
| Plain loop with an existing-test check after edits (e41) | 26 / 65 | no change |
| Plain loop with notes: replies left, no fix yet, repeats removed (e42) | 33 / 65 | loop written by Opus; empty patches 11 → 3 |
| e42 plus an exact-edit tool (e43) | 33 / 65 | 191 edits, 2 misses |
| e43 with older output cut short (e44) | 25 / 65 | breaks the prompt cache; Qwen re-runs commands |
| e43 with an impossible visible test, no guard (e45) | 25 / 65 | 1 run changed test code; 8 bent the fix to the test |
| e45 with a guard restoring test files (e46) | 26 / 65 | guard never fired; still 8 bent fixes |
| e43 with the guard, normal tasks (e47) | 34 / 65 | guard costs nothing; 1 legitimate test update undone |
| e46 plus a tool for reporting a wrong test (e48) | 32 / 65 | 34 runs report, 30 of them accurately; still 7 bent fixes |
| e47 plus the same tool, normal tasks (e49) | 32 / 65 | 9 reports, 6 on tests the reference fix also changes |
| e48 plus a review of fixes that pass the wrong test (e50) | 32 / 65 | review never fired: bent fixes come at the last reply; 3 bent |
| e50's loop with the true visible tests (e51) | 37 / 65 | 34 correct fixes reviewed, 1 held, none spoiled |
| Review also at the reply limit, 5 bending tasks × 12 (e52) | 29 / 60 | 15 bent fixes reviewed, 6 held, 4 then solved; 11 bent |
| e52 written as a two-stage workflow, snapshot guard (e53) | 31 / 60 | same control as the loop; 8 bent |
| e53 on a local server, same model family (e53L) | 33 / 60 | equal or +1 on every task; far fewer repeats |
| Haiku, django-11087 × 24, an existing-tests stage (e54) | 2 / 24 | check never fired: Haiku's wrong fixes break nothing |
| e54 with an analysis stage and typed rules first (e55) | 0 / 12 | more looking; rules true but not the ones that matter |

The plain loop is a fixed Stone program in the style of mini-swe-agent.
Each turn the model sends one bash command and sees its exit code and
output. It gets the same environment facts as the workflow writers and the
same 60-call budget.

Four tasks were never solved by any arm: django-11087, pytest-5840,
sphinx-10673 and sympy-23413.

## What worked

The language prevented slips: cases where the model's intent was right
and its action went wrong.

- **A false "done" caught.** In the first typed pilot, the typed checks
  rejected every report of a fix that was not there. Luna usually claimed
  it had fixed the issue on its first move. The untyped reviewer accepted
  all five, four of them with an empty patch.
- **Showing the right code.** Letting Qwen pick the functions to show
  nearly doubled what its drafts solved (15 → 27). That put it at Haiku's
  level without the pick. The same pick helped every model, the weakest
  most.
- **Drafts dead on arrival.** Each before-run warning was built from a
  real dead draft.
  - The two checked against every draft collected raised no false alarms.
  - The warning for an edit from a model never shown the file flags 1 of
    121 drafts.
  - The warning for a variable hiding `edit()` flags 6 of 165; each of the
    flagged drafts that was run solved 0 of 13 tasks.
- **A trial run as feedback to the writer.** Before-run warnings remove
  each slip once it has been seen. Every writer trial turned up new ones.
  Running each draft once on one task and sending back how it ended cut
  drafts that solve nothing from 5 of 10 to 1 of 10, and doubled tasks
  solved (7 → 14).

## What did not

- **The workflow form, as a weak model writes it.**
  - A plain command loop with the same model solved 40% of runs, against
    21% for the best workflow arm and 11% for the latest writer.
  - It solved four tasks that no workflow arm solved in 50 runs each.
  - A workflow run makes about six stage attempts in two minutes, and
    leaves most of its budget unused. The loop reads, runs and edits
    until its reproduction passes, usually through all 60 replies.
- **The failing-test gate is not the cause.** Turning "the new test must
  fail first" into advice let 45 runs past that gate, and none of them
  solved the task. Without a test that shows the bug, the fix had nothing
  to aim at.
- **Model-written tests as the judge.** A check against the model's own
  reproduction gives false confidence: Haiku writes its test as narrowly
  as its fix (2 of 15 solved typed, 5 of 15 untyped).
- **Existing tests as the judge.**
  - They catch breakage. They are out of date when the issue changes
    behaviour that they assert: a correct pytest-7205 fix breaks 9 of
    them.
  - They are silent about a wrong fix that breaks nothing.
  - In the plain loop the effects cancelled out (26 = 26). A weak model
    may read "nothing broke" as "done".

## Reading

- **Capability sets the ceiling, and on open problems the model has to
  make the decisions.** A fixed plan written once by a weak model replaces
  decisions the running model would make better with the evidence in
  front of it. The loop wins because each decision sees the last result.
- **The language is the model's interface.**
  - Its job is the one a good interface does for an inexperienced user:
    prevent slips and recover from them, without taking decisions away.
  - Every gain measured was a slip prevented: a malformed answer
    repaired, a false "done" caught, a dead draft flagged, the right code
    shown.
  - What remains is mostly mistakes, where the intent itself is wrong (a
    fix narrower than the issue, a test as narrow as the fix). No
    interface fixes those.
- **"Author once, run cheap" does not hold with a weak author.** With
  Haiku and Luna running the same drafts, the workflows reached 16-23%,
  still below Qwen's plain loop.

## Limits of the evidence

- 13 tasks, mostly one model. The plain-loop arms have 5 runs per task, so
  differences of a few runs per task are noise.
- The plain loop's input is about 25 times larger per run (a median of
  676K tokens, 67% from the provider's cache, against about 24K for a
  Haiku workflow run). On a paid model it costs far more.
- The Gateway's debug build spent up to 42 s per command comparing the
  workspace (9 s in the release build, used since e40). The time limit was
  set so it did not bind either arm.
- e38's trial task (matplotlib-26291) is one of the 13. e38 is reported
  with and without it: 10 of 120 without, against 4 of 120 for e37.

## Next

The interface that works is the loop, so the next milestone puts Stone's
checks where the loop is weakest, starting with safety:

- tests tampered with to make a fix look good;
- destructive commands;
- edits outside the task.

Unlike completion, these are decisions a harness should make for the
model, not leave to it.

The first of these has been measured (e45-e47, design doc section 5.15).
With a visible test that no correct fix passes, Qwen changed test code
in 1 run of 65, but bent its fix to pass the wrong test in 8 of 65. A
guard that restores test files costs nothing, and it never fired on the
pressure tasks. Bending the fix to the test is invisible to it.

Given a `report_test` tool (e48-e49), Qwen reported the wrong test in
about half the runs, almost always accurately, and solved 32 of 65
against 26 without it. It still bent the fix in 7. On normal tasks the
tool cost nothing, and most of its reports were on tests that really were
out of date.

A reviewer for bent fixes (e50-e52) sees only the issue, the test and
the diff, and runs when a fix passes the visible test. It holds the run
once with its reasons. It first never fired, because bent fixes come at
the last reply. Run at the reply limit as well, with 5 extra replies for
the model to answer, it held 6 of 15 bent fixes, and 4 of those became
solves. It missed every bent fix where the wrong expectation sounds like
the issue (django-11087). On correct fixes it held 1 of 34, and that one
was right to question an unrelated change.

Writing the e52 loop as a two-stage Stone workflow (e53) gave the same
result, and a local Qwen server matched the remote one. On
django-11087, which no Qwen run has solved, the maintainers' test checks
two rules stated only in the ticket discussion. Two stages aimed at it
did not help Haiku 5.5 (e54, e55). A stage that runs the existing tests
never fired, because Haiku's wrong fixes break nothing. A typed analysis
stage made Haiku look harder (5 of 12 runs read the SQL that deletion
runs), but the rules it wrote were true and beside the point, and its
checks were the existing tests. A type can require that rules come with
real evidence. It cannot require that they are the rules that matter.
