# Stone Typed Workflows

Status: initial vertical slice implemented and validated.

## Purpose

An attempt program should not ask a model to rediscover a stable procedure on
every action. Stone workflows encode that procedure as deterministic stages and
use the model only outside the proved path or inside an explicit repair
callback.

The core rule is:

> A stage advances only when its evidence function returns a satisfied,
> bounded evidence value.

An action's exit status is useful input, but it is not completion evidence by
itself.

## Values

The preferred LLM-facing declaration form is:

```stone
def repair_output(step):
    return run(["sh", "-c", "printf ready > artifact.txt"])

@stage(
    evidence=file_nonempty("artifact.txt"),
    repair=repair_output,
    max_attempts=1,
)
def build_artifact(step):
    return run(["sh", "-c", "exit 7"])

report = workflow_run(workflow("build-artifact", build_artifact))
```

`@stage` is syntax, not a general Python decorator. The frontend lowers the
decorated action definition to the same typed stage representation used by the
interpreter and future compilers. `file_nonempty` is a lazy typed evidence
specification: the runtime performs the workspace probe and constructs the
path/size reference, so the author does not need a checker callback.

The lowering boundary is intentional:

```text
@stage declaration
  -> typed stage + evidence-spec IR
  -> interpreter today / JIT compiler later
  -> identical evidence-gated runner semantics
```

New authoring constructs should lower into this kernel rather than duplicate
retry, evidence, or report policy in a second runtime.

A later task-shaped authorship experiment found that both the existing
`@stage` form and a proposed `workflow`/`stage` block were syntactically easy:
each passed 3/3 first responses. Moving evidence from nested declaration fields
to body-level `ensure` contracts produced 3/3 syntax-valid sources that were
28.5% smaller than the decorator form, and all three explicitly represented a
public stdout obligation that both header-evidence arms omitted. This supports
prototype lowering for code-like workflow blocks and re-checkable `ensure`
postconditions, while retaining this typed kernel. See
[Stone Staged Harness Syntax Experiment](STONE_STAGED_HARNESS_SYNTAX_EXPERIMENT.md).

The explicit semantic-kernel form remains available:

```stone
evidence = workflow_evidence(
    satisfied,
    summary,
    ["bounded:evidence-reference"],
)

stage = workflow_stage(
    "stage-name",
    evidence=check_stage,
    action=run_stage,
    repair=repair_stage,
    max_attempts=2,
)

plan = workflow("workflow-name", stage, ...)
report = workflow_run(plan)
```

`workflow_stage` and `workflow` return first-class typed control values.
`@stage` binds the decorated function name to the equivalent stage value. These
values may be passed through ordinary Stone functions, but cannot be serialized
into ordinary records or JSON.

Every handler takes one structured context record. An evidence handler must
return `workflow_evidence(...)`. Action and repair handlers must return a
record with a boolean `ok` field.

## Execution

For each stage, `workflow_run`:

1. checks evidence before taking an action;
2. skips an already-satisfied stage;
3. invokes the action at most `max_attempts` times; an action that raises
   an error, or returns a value of the wrong type, uses up an attempt like
   one whose evidence does not hold (see "Errors and attempts");
4. checks evidence after every action;
5. optionally invokes the repair handler, then checks evidence again;
6. advances only after a satisfied evidence check;
7. otherwise goes back to the stage named by `on_fail` while returns
   remain, or returns a compact failed workflow report.

Before step 1, a stage with `when=` calls its condition and is skipped when
the condition is false. See "Going Back And Conditions".

Evidence is deliberately bounded: a non-empty summary of at most 1,024
characters and at most 16 non-empty string references of at most 256
characters each. A satisfied result requires at least one reference.

The workflow runner does not hide callback errors, silently retry exceptions,
or infer success from `ok=true`. An error raised by a stage's action is
either a failure of that stage, when the stage declares `on_fail` (see
"Going Back And Conditions"), or the end of the program, naming the stage
and what was raised. Recursive `workflow_run` calls are rejected in
this first slice.

## Going Back And Conditions

A workflow is an ordered list of stages. Two stage fields let it depart
from running each stage once, in order. Both lower to the same stage value
and the same runner; there is no separate graph type.

Inside a `stage` block's body, `step` is the stage context, the same record
an `@stage` function receives as its argument: `step.stage_outputs`,
`step.returned`, `step.attempt`, and so on. A body that ends with
`return run([...])` hands that command's result to the stage's evidence, so
`ensure command_succeeded([...])` can see it; a body that falls off the end,
or leaves early with a bare `return`, reports a plain successful action (the
gate still decides whether the stage is done).

An `ensure` line is the stage's gate, not a statement in the body. It is
written once, at the stage body's indentation, and its expression is
evaluated when the stage is declared, before the body runs. So it cannot
sit inside an `if` or a function, and it cannot name the body's variables
or a value the body fills in later: `ensure command_succeeded(cmd)` only
works when `cmd` is already final at the top level. Two consequences:

- A gate that the body satisfies on every path checks nothing. A stage that
  writes its gate file whether or not its tests passed is always reported
  complete and never goes back.
- When the command that must succeed is only known while the stage runs
  (the tests it chose, say), return its result from the body and write the
  gate with no command. `ensure command_succeeded()` holds when the command
  the body returned exited with 0:

```stone
workflow check_fix:
    stage verify(goal="the chosen tests pass"):
        tests = ["tests/test_x.py"]
        return run(["python", "-m", "pytest", "-q"] + tests)
        ensure command_succeeded()
```

A body may return a `run_tests(...)` record instead: the gate then holds
only when the test run is `ok` (the runner's summary was found, at least
one test passed, and none failed), so a command that exits with 0 without
running any test does not pass it.

The form with no command is for a stage whose body is plain code. It is
rejected before the run on an `agent_loop()` stage, where the gate is
checked after every step and any command the model ran would satisfy it,
and on a body that never returns a value. A body that returns something
other than a command result leaves the gate unsatisfied, and the report
says so.

For a condition that is not one command's exit status, write the gate as a
function. It is called before the body as well, so it has to answer for
"not run yet", and a satisfied answer needs at least one reference:

```stone
state = {"tests": None}

def tests_passed(step):
    if state["tests"] is None:
        return workflow_evidence(False, "the tests have not run yet")
    return workflow_evidence(state["tests"], "the chosen tests", ["exit_code:" + str(state["tests"].exit_code)])

workflow check_fix:
    stage verify(goal="the chosen tests pass"):
        state["tests"] = run(["python", "-m", "pytest", "-q", "tests/test_x.py"])
        ensure tests_passed
```

```stone
def needs_repro(step):
    return step.stage_outputs["locate"].findings["has_test"].value == "no"

workflow fix_issue:
    stage locate(goal="find the code the issue is about", max_actions=8):
        agent_loop()
        ensure decision_recorded(resolved={
            "target_file": {"kind": "path", "question": "Which file holds the bug?"},
            "has_test": {"kind": "text", "question": "Does a test already show the bug? yes or no"},
        })

    stage repro(goal="write a test that fails because of the bug",
                inputs=["locate"], when=needs_repro, max_actions=8):
        agent_loop()
        ensure file_nonempty("tests/test_repro.py")

    stage fix(goal="change the code so the failing test passes",
              inputs=["locate"], max_actions=12):
        agent_loop()
        ensure command_succeeded(["python", "-m", "pytest", "-q", "tests/test_repro.py"])

    stage verify(goal="run the whole test suite",
                 inputs=["fix"], on_fail="fix", max_returns=2, max_actions=2):
        agent_loop()
        ensure command_succeeded(["python", "-m", "pytest", "-q"])

run fix_issue
```

**`on_fail="fix"`, `max_returns=2`.** When the stage's evidence is still
unsatisfied after its own attempts and repair, the workflow goes back to
the earlier stage `fix` and runs forward from there again.

- The stage gone back to always takes at least one action, even if its
  evidence already holds. A file gate left satisfied by the round that
  failed would otherwise skip it.
- Its context has `step.returned`: `failed_stage`, `returned_to`, `round`,
  `max_returns`, the failed evidence `summary`, and the failed stage's last
  `outcome`. The outcome's fields depend on what the failed stage's body
  returned: a command result has `exit_code`, `stdout_tail` and
  `stderr_tail`, but a body that returned nothing has only `ok` and `kind`.
  For every other stage `step.returned` is `None`. The standard
  `agent_loop` puts it in the model request. When the failed gate was
  `command_succeeded`, the summary also names up to five failing tests and
  ends with the last few hundred characters of the output (a test run's
  output, or a command's stderr), so a stage that only passes
  `step.returned.summary` on to the model still shows it what failed.
- It starts from the findings it recorded last time and may revise them.
- A stage whose `inputs` name a stage that ran again also takes at least
  one action. Any other stage in between keeps the usual rule and is
  skipped when its evidence already holds.
- The workspace is not rolled back.
- `max_returns` is 1 by default and at most 8. The count belongs to the
  stage that declares `on_fail` and is never reset in a run. When it is
  used up the workflow ends failed at that stage, as it would without
  `on_fail`.
- An error the stage's body raises (its own `raise`, a failed `edit`, a
  missing file, a mistake in its code) is a failure of the stage too. With
  attempts left the stage runs again (see "Errors and attempts"); after
  the last attempt the workflow goes back. The summary says
  `the stage body raised ValueError: ... (line 14: raise ValueError(...))`,
  naming the line that raised it, and `step.returned.outcome` is
  the error record (`type`, `message`, ...). When the returns are used up
  the workflow ends failed at that stage and `workflow_run` returns the
  report; the program keeps going. A stage without `on_fail` lets the
  error end the program, as before; its `error.trace` goes from the
  `workflow_run` line into the stage (a frame whose `function` is
  `stage <name>`) and on into any function the stage called.

**Errors and attempts.** An error the stage's body raises, or a value of
the wrong type it returns under `output=`, uses up an attempt, as a gate
that does not hold does. While attempts remain (`max_attempts`, 1 by
default) the body runs again, and the next attempt sees what went wrong:

- `step.error` is the error the previous attempt raised, as `except
  Exception as e` would see it (`step.error.type`, `step.error.message`),
  or None when the previous attempt returned (or on the first attempt);
- `step.evidence.summary` says the same in a sentence that names the line,
  `the stage body raised KeyError: dict has no key `k` (line 12: x =
  d["k"])`, as it gives a failed gate's summary after one;
- `step.previous` is still the value the stage last returned, if any.

After the last attempt, an error goes back under `on_fail=` or ends the
program, as above. When it ends the program, the message names the attempt
(``stage `fix` action raised ValueError (attempt 3 of 3): ...``). Errors
that stop the whole run (a used-up budget) are never retried.

```python
workflow task:
    stage fix(goal="edit", inputs=["locate"], output=FixDone, max_attempts=3):
        hint = "" if step.error is None else f"The last try failed: {step.evidence.summary}"
        plan = model.ask(f"Edit {locate.target}. {hint}", output=Edit)
        edit("/testbed/" + locate.target, plan.old, plan.new)
        return FixDone(diff=run(["git", "-C", "/testbed", "diff"]).stdout)
```

**`when=f`.** `f(step)` is called each time the stage is reached, before
its first evidence check. It must return `True` or `False`. On `False` the
stage is reported as `skipped`: no action, no evidence check, no
checkpoint, no entry in `completed_stages`, and no exported findings. A
later stage that names it in `inputs` finds no entry for it in
`step.stage_outputs`.

**Report.** `stages` holds one entry per stage, the latest. When some stage
declares `on_fail`, the report has `returns`: one record per return with
the fields of `step.returned`. A workflow that uses neither field reports
what it did before.

**Checked before the run.** These are rejected before any statement runs
when the source states them (a `workflow` block, or `workflow("name", a,
b)` over top-level `@stage` functions), and when the workflow value is
built otherwise:

- `on_fail` names itself, a later stage, or no stage;
- `on_fail` names a stage that has `when=`;
- `max_returns` without `on_fail`, or outside 1 to 8;
- an input names a stage that is not earlier;
- an input selects a field the producing stage does not declare, or with
  another kind;
- `command_succeeded()` with no command on an `agent_loop()` stage, or on a
  stage whose body never returns a value.
- a stage whose gate only checks files that an earlier stage's gate
  already checks (`ensure file_nonempty("/testbed/.scratch/setup.txt")` in
  both `setup` and `emit_patch`). Once the earlier stage is done the file is
  there, so the later stage's gate already holds when it is reached and its
  body never runs. This one is checked only where the source states the
  paths without calls (literals, names, `+`, f-strings); an earlier stage
  with `when=` does not count, since it may be skipped.
- `decision_recorded(...)` as the gate of a stage whose body is plain code
  and returns nothing: only a stage where the model acts (`agent_loop()`)
  or a body that returns its own decision record can satisfy it. Gate such
  a stage on a file its body writes.
- an `@stage(...)` function whose body returns nothing. Its action must
  return a record with a boolean `ok` (`return run(cmd)`); a stage in a
  `workflow` block needs no return, since the block adds one.

These are reported as warnings; the program still runs:

- a stage that takes input from a stage with `when=`;
- a workflow the program declares but never runs (no `workflow_run(...)`
  or `run name` anywhere). It is not an error, because a later call in the
  same session may run it.
- stages of one workflow that share a top-level dict or list that one of
  them changes (`state["files"] = ...`, `state["notes"].append(...)`): what
  one stage hands the next is then invisible to the before-run check. Use
  `output=` and `inputs=` instead (next section).
- a stage whose `validate=` function reads only fields that every `return`
  of the stage sets to the same literal, such as a stage that writes a new
  test and returns `Repro(path=..., failing=[])` without running it while
  its check rejects an empty `failing`. The check gives the same answer on
  every attempt, so `max_attempts` cannot help; compute the field in the
  stage (run the test and list what fails).

## Handing Values Between Stages

A stage written as code hands a value to later stages by declaring its type
with `output=` and returning it:

```stone
class Located(Record):
    files: list[str]
    terms: list[str]

class Verdict(Record):
    problems: list[str]
    note: str

def no_problems(verdict):
    return verdict.problems

workflow solve:
    stage locate(goal="the files the issue is about", output=Located):
        ...
        return Located(files=files, terms=terms)

    stage fix(goal="edits that apply", inputs=["locate"]):
        notes = [] if step.returned is None else [step.returned.outcome.note]
        ... locate.files ...
        ensure file_nonempty("/testbed/.scratch/fix.diff")

    stage verify(goal="the bug is gone", inputs=["locate", "fix"],
                 output=Verdict, validate=no_problems, on_fail="fix", max_returns=3):
        ...
        return Verdict(problems=problems, note=note)

report = workflow_run(solve)
```

- **The value is the gate.** The body must return a value of the `output=`
  type on every path. `validate=f` is called with it and returns a list of
  problems, empty when the value is acceptable, as `model.ask(...,
  validate=f)` does. The stage is done when the value passes; further
  `ensure` lines are allowed and must hold too, but none is needed. Problems
  from `validate=` are the gate's summary, so with `on_fail=` the stage
  gone back to reads them in `step.returned.summary`.
- **A stage with `output=` always runs** when it is reached: its gate is
  the value it returns, and there is none before it runs.
- **Reading it.** Inside a stage that lists `locate` in `inputs=`, the name
  `locate` holds the value `locate` last returned. The block binds it
  through a function annotated with `Located`, so the before-run check
  knows its fields: `locate.filez` is rejected before the run, naming the
  record's real fields. A stage that is not listed in `inputs=` cannot read
  it, and the error says to add it. When `when=` may skip the producer, the
  name is `None` in that case.
- **Wrong type.** A body that ends without returning a value, or returns
  another type, is an error of the stage's body: it uses up an attempt (see
  "Errors and attempts"); after the last one, with `on_fail=` the workflow
  goes back with the error in `step.returned.summary`, and without, the
  program stops, naming the stage, the declared type, and what came back.
- **Its own last value** is `step.previous` (None the first time): the
  value the stage's body returned when it last ran, whether or not its gate
  held. Use it for what a stage keeps across its own rounds.
- **After a go-back**, `step.returned.outcome` in the stage gone back to is
  the value the failed stage returned.
- **After the run**, `report.outputs.<stage>` is each such stage's last
  returned value (None for one that never returned). `report.outputs` is
  present only when some stage declares `output=`.
- `stage_output(name)` reads the same values while the workflow runs; it is
  what the `@stage` and `workflow_stage(...)` forms use, since only a
  `workflow` block binds input names. `step.stage_outputs["locate"]` is
  the same value too, for a listed input, so a helper function that is
  passed `step` can read the stage's inputs.
- `step.locate` is not the value: the stage context's fields are fixed, and
  reading one it does not have is rejected before the run.
- The value is the stage's own record, not a copy: return a new record from
  a later stage rather than changing it in place.
- `step.previous`, `step.returned.outcome`, and `report.outputs.<stage>`
  are the records as the stages returned them (`isinstance(v, Verdict)` is
  true, and they can be passed where a `Verdict` is expected), but the
  before-run check does not know their types; only input names are typed
  before the run. `report.outputs.<stage>` is None for a stage that never
  returned, so test it with `is not None` before reading its fields;
  `step.returned.outcome` is the error's record instead when the stage
  that went back raised, so test it with `isinstance(outcome, Verdict)`.
  `hasattr` and `getattr` are not in Stone; the check that rejects them
  says, for the value probed, which of these it is and what its fields
  are.
- `output=` is for stages written as code. An `agent_loop()` stage hands on
  its recorded findings instead (see "Explicit typed stage inputs").

**Checked before the run.** A stage with `output=` whose body never
returns a value; one that returns a record of another declared class
(`return Verdict(...)` under `output=Located`); one that is an
`agent_loop()` stage; one gated by `command_succeeded()` with no command
(its body returns the record, not a command result); a stage that reads an
earlier stage's value without listing it in `inputs=`; a field the record
does not have; a stage name that is also a top-level name, which the
stage reading it would lose; `step.<name>` for a name the stage context
does not have (`step.locate`, `step.atempt`); and a `validate=`, `when=`, or
`repair=` function that cannot be called with exactly one argument (`def
check():` given as `validate=check`; it receives the returned value, and
`when=` and `repair=` receive `step`).

## Stage-Scoped Repair

`workflow_patch` constructs a new workflow by replacing exactly one named
stage:

```stone
base = workflow("build", compile, bundle_runtime_broken, verify)
repaired = workflow_patch(
    base,
    "bundle_runtime_broken",
    bundle_runtime_fixed,
)
report = workflow_run(repaired)
```

The base value is unchanged. The replacement retains the target's ordered
position, a missing target fails, and a replacement name that collides with
another stage fails. The resulting report includes bounded
`patches=[{target, replacement}]` provenance. This makes a repair a typed,
stage-local program transformation rather than whole-program regeneration.

For a model-authored or otherwise data-driven selection, pass an exact patch
record followed by the explicitly allowed replacement stages:

```stone
class Patch(Record):
    target: Literal["bundle_runtime_broken"]
    replacement: Literal["bundle_runtime_fixed", "bundle_runtime_alternate"]

choice = model.ask(messages, output=Patch)
repaired = workflow_patch(
    base,
    {"target": choice.target, "replacement": choice.replacement},
    bundle_runtime_fixed,
    bundle_runtime_alternate,
)
```

The record must contain exactly the string fields `target` and `replacement`.
The named replacement must resolve to one of the supplied
`workflow_stage` values. Missing fields, extra fields, repeated candidates, and
unlisted replacements fail before the workflow runs. This keeps model output
as bounded typed data; it does not dynamically evaluate authored source or
grant access to undeclared stages. See the runnable
[`workflow_model_patch_canary.stone`](../examples/scripts/workflow_model_patch_canary.stone)
for a live `model.ask` example.

The intended control pattern is:

```text
proved stage -> repairable checkpoint -> later stage fails
  -> supervisor inspects evidence
  -> patch only the failed stage
  -> second repair restores the proved frontier
  -> earlier stage is already_satisfied
```

When several candidates are plausible, treat model selection as a proposal,
not as acceptance:

```text
model proposes an admitted candidate
  -> run it from the repairable checkpoint
  -> reject it if stage evidence fails
  -> run an untried candidate from the same checkpoint
  -> accept only a candidate that satisfies final evidence
```

The runnable canary deliberately supports this bounded fallback. This explicit
control flow is also a lowering target for a future Stone candidate-exploration
construct; failed candidates remain ordinary attempt outcomes rather than
prompt-only reasoning.

When an attached controller reports its final value, Waymark also bounds each
result, error, and detail document below the Gateway authority limit.
Oversized recursive diagnostics are compacted deterministically with preserved
error identity and `_waymark_compaction` metadata; they are not allowed to turn
a useful task failure into a failed report syscall.

### Candidate Contracts And Outcomes

A candidate at this boundary declares:

```text
identity
task-specific input
assumptions and applicability obligations
expected acceptance evidence
```

A stage-patch candidate additionally names its target stage and expected stage
evidence in task-specific input.

Schema validation can prove only that a proposed identity is admitted. The
candidate must still run in an isolated attempt restored from the relevant
semantic checkpoint. Fresh evidence, not the model proposal or an action's
`ok` field, decides acceptance.

An unsatisfied candidate is an expected bounded `CandidateOutcome` so the
supervisor can eliminate it and continue. Authority denial, provider loss,
corrupt checkpoint state, and similar infrastructure faults remain structured
exceptions. A subsequent attempt is meaningful only if it changes the
candidate, assumptions, evidence, or stage-local program.

The first convenience interface is now the visible ordinary-Stone
[`bounded_attempt_explore.stone`](../examples/scripts/bounded_attempt_explore.stone)
library. Its `candidate(...)` records expose identity, assumptions, and ensures.
Its compatibility `explore(checkpoint=...)` control accepts a raw parent-owned
checkpoint. New programs use
`explore_frontier(frontier=semantic_frontier(...))`, which applies the same
policy loop to parent-owned and retained repair frontiers. Both lowerings carry
the same optional bounded context projection, evidence checks, accept/discard,
and scope cleanup. Expected rejection remains a bounded outcome while
controller/infrastructure failure remains exceptional.

In a three-pair authorship comparison, the library arm passed 3/3 first
responses with no repair and averaged 390 authored bytes. Explicit lifecycle
control passed 1/3 first responses and 2/3 after two repairs, averaging 2,523
bytes among passing sources. See
[Stone Bounded Exploration Authorship Experiment](STONE_BOUNDED_EXPLORATION_AUTHORSHIP_EXPERIMENT.md).
Dedicated syntax should still wait until the same source survives multiple
task shapes.

## Stage Checkpoint Declaration

Stage checkpoints should be semantically visible but physically
provider-neutral:

```stone
@stage(
    evidence=file_nonempty("/app/project/build/output"),
    checkpoint="workspace",
)
def build(step):
    return run_complete(...)
```

The declaration accepts `none`, `workspace`, `forkable`, `repairable`, or
`auto`.
The implemented first slice has these semantics:

1. `none` is the default and creates no checkpoint;
2. `workspace` requests a Gateway workspace/environment-map checkpoint plus
   the bounded attempt-memory frontier, only after fresh post-action or
   post-repair evidence is satisfied;
3. `auto` currently selects that `workspace` checkpoint bundle;
4. an already-satisfied or failed stage does not create a checkpoint;
5. the stage report exposes an opaque `reference`, selected policy, captured
   planes, workspace and memory revisions, creation cost, and stable failure
   code, but no host path;
6. `forkable` additionally seals the tool-environment plane when it is absent
   or reconstructable from a locally materialized immutable image;
7. attached containers and mutable provider roots fail closed with
   `checkpoint_plane_unavailable` unless the provider exposes an authorized
   snapshot contract;
8. `repairable` captures the same planes as `forkable`, but the Gateway retains
   only the newest such frontier across attempt failure. A repair spawned from
   that checkpoint restores workspace, memory, and tool environment; failure
   leaves it reusable, while acceptance, rollback, commit, or publication
   consumes it.

The parent attempt owns its Stone stage checkpoints. They may be borrowed by
multiple child forks and survive child finish; parent finish reclaims them.
Repairable checkpoints are the explicit exception on failure, with
newest-frontier replacement bounding retention.
Explicit diagnostic checkpoints retain their independent lifecycle and cannot
be used as attempt-fork frontiers.

Stone deliberately does not expose `linux_env.checkpoint()`. The program knows
which stage boundary is valuable, but Gateway retains authority over provider
support, secret and mount exclusion, budgets, deduplication, retention, and
garbage collection. Running Linux processes are excluded by default;
application-native resumable artifacts are preferred when work must continue
mid-stage.

The lowering is:

```text
@stage(checkpoint="workspace")
  -> typed stage checkpoint policy
  -> satisfied evidence transition
  -> Gateway workspace + attempt-memory checkpoint request
  -> opaque checkpoint ref in the workflow report
```

The first `forkable` lowering replaces the workspace-only request with a
Gateway composite checkpoint containing an opaque tool-environment generation
and disposition. Gateway resolves a declared image to its immutable provider
identity, stores that identity only in the host reconstruction record, and
gives the child an opaque selector. The child receives a fresh provider
instance with its own workspace branch; no process, socket, or provider
instance identity is cloned.

The preferred Stone interface keeps the opaque reference and its ownership
mode inside a nominal task-owned capability:

```stone
report = workflow_run(workflow("prepare", dependencies))
frontier = semantic_frontier(report.stages[0].checkpoint)
child = attempt_branch(frontier, input={"strategy": "alternate"})
```

For a retained checkpoint owned by a failed child, the author supplies the
owner once:

```stone
failed = attempt_retain_failure(scope, attempt_join(failed_child))
inspection = failed.inspect(include_details=True, trace_limit=40)
frontier = semantic_frontier(checkpoint, owner=failed)
child = attempt_branch(frontier, input={"strategy": "repaired"})
```

The retained object keeps the failed outcome and cleanup obligation together
during diagnosis. It does not decide that missing evidence is dispensable. A
parent may pass `inspection` and the public evidence contract to a critic and
propose a relaxation, but requirement mutation remains an explicit
harness-authorized transition. Discarding the failure or closing its scope
reclaims the child and drops the in-memory full outcome; the archived trace
remains available for bounded inspection.

`attempt_branch` selects the authorized parent fork or repair restoration
without exposing raw workspace-source records. Gateway still validates the
checkpoint, owner, task tree, captured planes, and budget. The child receives
the checkpoint's workspace and bounded memory frontiers, so later parent files
and memory cannot leak into the branch.

Every created stage checkpoint reports deterministic `guidance`; a frontier
also exposes its measured `cost` and budget-aware guidance, not raw authority
identifiers. Seal duration at or above ten seconds, five percent of remaining
attempt time, or large retained storage recommends reuse. Evaluation
diagnostics report branch counts and unused constructed frontiers. This is
guidance rather than automatic placement: declare a frontier at a likely
exploration or repair boundary, reuse it across bounded candidates, and avoid
sealing equivalent state.

In a frozen three-pair authorship comparison, raw and typed controllers both
passed 3/3 after at most one repair and both emitted zero redundant seals. The
typed programs averaged 42.7 lines versus 53.7 for raw control, but one typed
draft required repair after replacing its child handle with the record
returned by `attempt_accept`; all raw drafts passed initially. This does not
establish an authorship-rate gain. It does identify the next typing seam:
lifecycle reports should not be easy to confuse with the capabilities they
transform.

The follow-up makes that seam nominal. `attempt_accept` now returns an
`attempt_acceptance` transition:

```stone
accepted = attempt_accept(root, child)
selected = accepted.selected
```

`accepted.selected` retains type `attempt_handle`; the acceptance itself
carries `status`, `attempt`, `parent`, `child`, and import-diff fields. Stone
function annotations recognize the attempt-control types, so a parameter
declared `repaired: attempt_handle` rejects an `attempt_acceptance` before
entering the helper body and emits targeted repair guidance. These stable
runtime tags are also a useful boundary for future JIT work, without requiring
static inference in the current interpreter.

A fresh one-pair, no-repair authorship smoke passed both interfaces on the
first response. The typed draft preserved its repaired handle across
`attempt_accept` and used 27 lines versus 55 in the raw draft. Treat this as a
learnability canary only; the earlier frozen three-pair result remains the
comparative evidence.

This initial backend is deliberately narrow. If setup has already changed a
container root, `forkable` fails because immutable-image reconstruction would
lose those changes. Likewise, accepting a child after it starts a mutable
provider container fails with `fork_join_plane_unavailable`: the workspace
cannot be accepted while silently dropping the selected provider-root state.
Mutable Docker/VM generation snapshot and join are the next provider slice.

## Example

An inspection stage can declare the semantic inputs required downstream:

```stone
workflow project:
    stage inspect(goal="resolve build requirements", max_actions=4):
        agent_loop()
        ensure decision_recorded(fields=[
            "source_layout",
            "toolchain",
            "frame_backend",
            "runtime_contract",
        ])
```

`max_actions` is a containment policy, not a required prediction of task
length. Omitting it, or setting it to `0`, leaves an agent-loop stage without
an action-count limit; evidence satisfaction, cancellation, and external
resource policy still terminate execution. A positive value bounds the stage
when a parent wants a contained child probe or a benchmark needs comparable
work. Large design-exploration budgets should not change the controller's
phase schedule: the standard stage agent derives its next mode from evidence
and prior outcomes rather than from the fraction of budget consumed.

The Doom V42 rollout supports that separation. With a 200-action ceiling,
inspection, build, and execution completed in 14, 13, and 17 actions; every
stage would have exceeded its previous small ceiling, while none came close to
200. The workflow still failed the official verifier for a different reason:
`stdout_nonempty()` accepted a VM termination diagnostic, and
`file_valid(format="bmp", nonempty=True)` accepted a separately generated
58-byte 1x1 BMP. The verify stage then observed those retained facts as already
satisfied and took no fresh action.

Typed evidence therefore needs semantic and provenance strength as well as
shape. The standalone image violated the public requirement that the supplied
backend write drawn frames, so that provenance lesson is valid. However, the
frozen task instruction did not publish the verifier's exact stdout marker,
640x400 dimensions, or 95% image-similarity threshold. Rejection on those
hidden criteria is a specification/verifier mismatch, not evidence against the
programming model. Task harnesses should be able to require declared
predicates over observable output and artifact properties, tie an artifact to
the action that produced it, and require a fresh observation at an acceptance
boundary. A verifier result that cannot map to a public requirement should be
classified separately. These remain generic evidence forms; the runtime
should not encode task-specific verifier answers.

Artifact:
`../../waymark-gateway/target/runs/staged-stone-doom-v42-action-budget-200-terra/cell/cell.json`.

The matched public-contract follow-up sharpened this result. With the exact
stdout marker, 640x400 dimensions, 95% image threshold, timeout, and producer
requirement visible in the task, the model no longer fabricated a BMP or
treated PC-0 termination as success. After one runtime-diagnostic fix, it
completed inspection and build but spent at least 78 execution actions on the
ELF/VM boundary until the 900-second parent deadline. The official verifier
did not run.

This is evidence for public specifications, but also against prompt-only
enforcement. The unchanged Stone harness still encoded only nonempty stdout
and BMP shape. Public acceptance clauses should lower to typed evidence when a
predicate exists, while unlowered clauses remain visible obligations that
prevent an unsupported completion claim. Action ceilings and wall-time policy
remain orthogonal: this cell hit wall time far below its 200-action ceiling.

Artifacts:
`../../waymark-gateway/target/runs/staged-stone-doom-v45-explicit-public-contract-matched-terra/cell/cell.json`
and
`../../waymark-gateway/target/runs/staged-stone-doom-v46-explicit-public-contract-evidence-fix-terra/cell/cell.json`.

The standard stage agent's `decide` action must provide an answer plus a
non-empty finding for each field. The runtime rechecks those fields before the
stage advances and reports the missing names. This proves that the typed
decision record exists; artifact, command, and external verifier evidence must
still validate its consequences.

A typed shape gate also does not imply that a finding is resolved. A task cell
can satisfy a required non-empty field with an honest statement that the fact
is still unknown. Resolution therefore needs explicit state and a compact
observation basis, while final correctness remains under fresh evidence gates.

The experimental stateful form is:

```stone
ensure decision_recorded(resolved=["source_layout", "toolchain"])
```

Each named finding is a bounded `{state, value, basis}` record. `state` is
`resolved` or `unknown`; both are representable, but only `resolved` satisfies
the contract. An honest unknown therefore keeps the stage open and its value
and basis explain what remains missing. `basis` is compact semantic provenance,
not authoritative proof; artifact, command, and verifier gates retain that
role. The older `fields=[...]` form continues to accept structural strings.

In the first task-shaped run, the model used `unknown` honestly and the runtime
kept the inspection stage open. That prevents a bad handoff, but it also showed
that a partial finding publication consumes a stage action just like a file
observation. Finding state and budget accounting are therefore separate design
axes: retain the strict state gate, then make incremental publication cheaper
or give it an explicit budget class.

### Runtime-owned incremental findings

The workflow kernel now retains one bounded finding map per stage and exposes
it as `step.findings`. An action may return `finding_values={field: value}` for
facts established by its prior tool outcome. The kernel accepts only declared
resolved fields, creates the `{state: "resolved", value, basis}` record, and
derives `basis` from that prior action. Explicit nested `finding_updates` and
decision findings remain supported as the lower-level compatibility surface.

The standard controller presents the smaller form as a top-level
`learned={field: value}` action annotation and accepts
`unknown={field: reason}` on the bounded final report. Only unresolved fields
appear in those schemas. `learned` is unavailable until a real `read`, `write`,
`run_linux`, or `run_complete` outcome exists, so a schema error or prose
decision cannot become provenance. The final decision requires only its
answer; evidence evaluation reads the accumulated kernel state.

For resolved-decision stages, unresolved fields admit only tool/probe actions.
Decision actions become available once all fields resolve, or on the last
action so failure can be reported honestly. The schema prompt is generated
from the same state. Validation failures for `oneOf` action schemas enumerate
allowed discriminators and describe the nearest branch, making the recovery
visible to the model.

A Doom rollout used this form without a separate publication action and
retained `source_layout` with basis `runtime:action:1:read:.`. It then failed
safely with the other three fields named as missing. This validates incremental
state retention and control gating; it does not yet validate evidence
acquisition policy. Field-directed probes are the next open construct.

### Field-directed probes

`decision_recorded(resolved=...)` also accepts typed finding descriptors:

```stone
ensure decision_recorded(resolved={
    "source_layout": {
        "kind": "path",
        "question": "Which directory contains the Doom C sources?",
    },
    "toolchain": {
        "kind": "command",
        "question": "Which compiler and flags produce the target ELF?",
    },
})
```

The kernel exposes these as `step.finding_specs` and retains bounded
`step.probes`. On a resolved-finding stage, each ordinary tool action carries
`for_field`; a later action may carry `resolves={field: interpretation}`. The
kernel accepts a resolution only when that field has a retained observation,
copies the observation's runtime-owned basis into the finding, and marks the
probe resolved. A response may resolve one observed field while probing the
next. The compatibility forms `finding_values` and `finding_updates` remain
available but are no longer the standard controller surface.

The Doom comparison improved obligation coverage from one of four fields to
four of four. It still failed safely: only `source_layout` resolved. Compiler
discovery failed, a shallow source listing did not identify the supplied frame
backend, and the bounded prefix of `vm.js` did not reach its invocation logic.
This separates two concerns that the earlier interface conflated:
field-directed scheduling works, but an observation is not necessarily
sufficient evidence. The next acquisition construct should support focused
search/tail or other typed probes, an explicit insufficient/refine state, and
retry budget beyond one probe per field.

Artifact:
`../../waymark-gateway/target/runs/staged-stone-doom-v24-field-directed-probes-terra/cell/cell.json`

The acquisition follow-up exposes native recursive `find` and bounded
literal/regex `search` actions, plus byte-offset, tail, and streamed line-range
reads. Probe refinements retain a bounded revision and up to four runtime-owned
bases. Scheduling covers fields with no observation before revisiting an
observed field. An empty tool result is now retained as `insufficient`, so it
cannot be resolved until a non-empty refinement supplies evidence.

This removed two concrete controller failures. The first rollout exposed the
new tools but starved three fields while repeatedly reading `vm.js`; it also
found that a line range was incorrectly sliced from only the first 8 KiB. After
streaming line ranges and coverage-first scheduling, Doom completed inspection
in five actions with four resolved fields, built a valid MIPS ELF, and reached
the run stage. It then failed because the produced conventional Linux ELF ran
only nine VM instructions and emitted no frame; the final repair also replaced
the required exact `node vm.js` command with a build-and-run shell command.

The Rust acquisition path is not the bottleneck: a local recursive find over
95 C files, symbol search, and 4 KiB tail read took about 40 ms. The successful
inspection/build rollout spent about 150 seconds overall and made 23 model
calls. The next typed-acquisition problem is semantic sufficiency: non-empty
evidence must answer the field question (for example, freestanding VM ABI and
entry requirements), and a failed multi-contract run gate needs a more useful
contract-directed repair interface.

Artifacts:
`../../waymark-gateway/target/runs/staged-stone-doom-v25-native-acquisition-terra/cell/cell.json`
and
`../../waymark-gateway/target/runs/staged-stone-doom-v26-streamed-lines-coverage-terra/cell/cell.json`

### Executable finding-evidence predicates

A finding descriptor may now state a small, mechanically checked acquisition
obligation:

```stone
ensure decision_recorded(resolved={
    "runtime_contract": {
        "kind": "text",
        "question": "Which ELF sections and entry symbol does vm.js use?",
        "evidence": {
            "tool": "read",
            "contains": ["sectionsToLoad", "symbolName === 'main'"],
            "success": True,
        },
    },
})
```

`tool`, `contains`, and `success` are optional, but at least one must be
present. The runtime evaluates them against the full tool outcome while
retaining only bounded summaries and the matched required strings. A wrong
tool, wrong success state, empty result, or missing string marks the probe
`insufficient` and records the exact unmet condition. Predicate-backed fields
cannot be resolved through the legacy unproven finding-update paths.

This form was learnable after the authoring prompt showed the complete
`agent_loop()` plus `decision_recorded(resolved=...)` shape and enumerated the
four valid finding kinds. Two earlier canaries respectively misplaced the
predicate on `agent_loop` and invented a fifth kind; the corrected canary
authored and passed Stone admission on its first response. This is evidence
that the construct is learnable with a concrete grammar example, not that
field questions or predicates can yet be inferred automatically.

The Doom runs exposed two useful semantics. First, matching against a retained
2 KiB summary produced a false negative when required text appeared later in a
file; matching the full outcome while retaining only matched needles fixes
that without growing memory. Second, a successful-command predicate was wrong
for toolchain discovery: proving that a compiler is absent and an installable
package exists is useful evidence despite a failed lookup. The final predicate
therefore asks for a `mips` tool or installation strategy without requiring a
successful lookup.

With those corrections, inspection resolved all four fields and the workflow
advanced to build. The build stage did not receive the verified findings,
however; workflow context currently exposes only completed stage names. It
rediscovered some facts and exhausted its budget while looking for the already
known header. The next typed-workflow construct should therefore expose
bounded, typed outputs from completed stages to dependent stages.

Artifacts:
`target/runs/staged-harness-finding-evidence-authorship-v3-terra/aggregate.json`,
`../../waymark-gateway/target/runs/staged-stone-doom-v27-finding-evidence-predicates-terra/cell/cell.json`,
`../../waymark-gateway/target/runs/staged-stone-doom-v28-full-outcome-predicates-terra/cell/cell.json`,
and
`../../waymark-gateway/target/runs/staged-stone-doom-v29-toolchain-strategy-terra/cell/cell.json`.

### Explicit typed stage inputs

Resolved decision fields already define a stage's semantic output schema. A
later stage can now name the earlier stages whose outputs it consumes:

```stone
workflow project:
    stage inspect(goal="resolve build inputs", max_actions=8):
        agent_loop()
        ensure decision_recorded(resolved={
            "source_layout": {
                "kind": "path",
                "question": "Where are the sources?",
            },
        })

    stage build(
        goal="build the artifact",
        inputs=["inspect"],
        max_actions=8,
    ):
        agent_loop()
        ensure artifact("output", format="elf")
```

`inputs` accepts at most eight unique names and each must identify an earlier
stage in the same ordered workflow. The runtime projects only those stages
into `step.stage_outputs`. Each declared finding retains its `kind`, `state`,
`value`, and runtime-owned `basis`; stages without resolved-decision fields
export an empty finding map. The standard controller places this record
directly in the model request and tells the model to consume it before
rediscovering the same facts. This makes dataflow explicit and keeps automatic
context growth governed by authored dependencies.

A blind low-reasoning canary used `inputs=["inspect"]` correctly on its first
response and passed actual Stone admission. In the Doom comparison, v29
completed inspection but exhausted all 12 build actions. With the typed
handoff, v30 completed inspection in 12 actions, completed build in nine, made
a valid MIPS ELF, and reached the run stage. The run still executed only nine
VM instructions and produced no frame, which is the known ABI/runtime failure
rather than a handoff failure.

The output quality remains part of the spec. Inspection established that
`my_stdlib.h` was required but not where to obtain it, so build still searched
for the header and eventually authored a compatibility version. Typed
transport prevents forgetting; it cannot strengthen an underspecified
finding. A later experiment may add field-level consumers or stronger output
types, but should preserve the explicit dependency boundary.

Adding stage inputs initially enlarged the recursive runtime-value enum enough
to overflow the standard-controller test stack. Grouping goal and input
metadata behind one owned box reduced the enum footprint below its previous
size. This keeps per-value stack cost from growing with each new stage feature.

Artifacts:
`target/runs/staged-harness-stage-inputs-authorship-v1-terra/aggregate.json`
and
`../../waymark-gateway/target/runs/staged-stone-doom-v30-typed-stage-inputs-terra/cell/cell.json`.

### Field-typed stage inputs

The all-fields form remains useful for small interfaces. Consumers may now
select and type-check individual fields when a producer exports more than they
need:

```stone
stage build(
    goal="build the artifact",
    inputs={"inspect": {
        "source_layout": "path",
        "toolchain": "command",
    }},
    max_actions=8,
):
    agent_loop()
    ensure artifact("output", format="elf")
```

Workflow admission rejects a missing producer field or a kind that differs
from its `decision_recorded(resolved={...})` descriptor. Runtime projection
then includes only the selected fields. `inputs=["inspect"]` remains the
compact compatibility form and imports all of that stage's resolved findings.

A fresh low-reasoning canary authored two correct selective interfaces on its
first response: build consumed all four inspection fields, while execute
consumed only `vm_abi`. The generated 81-line harness passed actual Stone
admission without repair. This supports keeping field-typed inputs as an
optional strict boundary. It does not yet show better task success, so no new
Doom execution is claimed for this mechanically equivalent projection slice.

Artifact:
`target/runs/staged-harness-typed-input-fields-authorship-v1-terra/aggregate.json`.

### Exact repair edits and terminal diagnostics

The first behavioral follow-up did not reach the selective run-stage input.
After an invalid v31 cell exposed a stale LibOS guest binary, conformant v32
and v33 cells both completed inspection but exhausted the build budget. The
build projection was identical to the import-all form because it selected all
four inspection fields, so these failures do not show a field-selection
regression or benefit.

The v32 trace did expose an avoidable repair hazard: the visible controller
offered whole-file `write` but not Stone's exact-match `edit`, and one partial
Makefile read was followed by a destructive replacement. The standard library
now admits:

```json
{"tool":"edit","input":{"path":"Makefile","old":"CC ?= cc","new":"CC = target-gcc"}}
```

It reports the replacement count and fails rather than guessing when `old`
does not match. A focused runtime test covers dispatch. In v34 the model chose
the new edit action after reading the Makefile; later, when several changes
could be combined with a build, it still reasonably chose a shell command.
The interface is therefore useful but not a replacement for general commands.

More importantly, the controller was retaining the beginning of an already
bounded `stderr_tail`. On long compiler output this removed the terminal error
that made the tail valuable. It now keeps the final N characters. V34 retained
and acted on successive terminal failures: missing compiler, X11 backend,
`my_stdlib.h`, an invalid `__start` rewrite, and finally the CRT `__start`
collision. It still exhausted 12 build actions, but no longer needed a manual
log-redirection round merely to reveal the hidden error.

The remaining failure is semantic rather than transport: inspection exported
the separate facts that the backend defines `__start` and the VM selects
`main`, but not a reconciled linking/entry strategy. The next experiment should
first test a dedicated relational finding for that compatibility obligation
before adding a richer structured-finding type.

Artifacts:
`../../waymark-gateway/target/runs/staged-stone-doom-v32-field-typed-inputs-terra/cell/cell.json`,
`../../waymark-gateway/target/runs/staged-stone-doom-v33-native-edit-terra/cell/cell.json`,
and
`../../waymark-gateway/target/runs/staged-stone-doom-v34-terminal-diagnostics-terra/cell/cell.json`.

### Relational finding result

A fresh low-reasoning author produced a valid five-finding harness on its first
response. Its `startup_strategy: command` question explicitly related backend
`__start`, VM-selected `main`, and compiler CRT policy, and build consumed the
field through its typed input record. This supports the authorability of a flat
relational obligation.

Execution showed that the obligation is not yet robust. The acquisition agent
satisfied `contains=["__start", "main", "crt"]` by printing those markers.
The decision agent correctly refused to interpret that as a concrete strategy,
left all findings unknown, and failed the evidence gate after six actions. The
same six-action budget allowed only one probe for each of five fields plus the
decision, so truncated or empty observations could not be refined.

The next construct should distinguish acquired findings from derived findings.
A derived field should cite runtime-owned dependencies on already observed
fields and ask the model to synthesize a typed value from their provenance; it
should not acquire its own arbitrary substring-bearing outcome. Stage-budget
diagnostics or inference should also reserve refinement capacity based on the
number of evidence obligations.

Artifacts:
`target/runs/staged-harness-relational-startup-v1-terra/aggregate.json`
and
`../../waymark-gateway/target/runs/staged-stone-doom-v35-relational-startup-terra/cell/cell.json`.

### Evidence-aware shell feedback

The next three cells tested whether the workflow runtime and visible controller
could use the active finding contracts to make tool feedback more informative.
Probe state now carries bounded `warnings` and structured `recommendations`.
The runtime keeps truncated results open, does not count required markers
generated by `echo` or `printf`, detects likely regex syntax passed to literal
search, and warns about repeated insufficient probes. The controller exposes
remaining-budget pressure and recommends the least-revised field without
making that policy authoritative.

That last distinction came directly from execution. A hard least-revised-field
enum caused four reasonable actions to fail schema validation in v37. The v38
advisory form allowed the model to deepen any unresolved field and resolved
three of five findings—source layout, backend entry, and VM ABI—with retained
runtime provenance. V35 had resolved none. Focused `find`, corrected literal
`search`, and a range read around the VM's symbol loader replaced broad or
shallow observations.

The two remaining findings clarify the next boundary. A missing compiler needs
a permitted environment-transition or contract-refinement path, while startup
strategy is a derived finding over backend, VM, and toolchain facts. Tool advice
improves acquisition but cannot manufacture either semantic transition.

Artifacts:
`../../waymark-gateway/target/runs/staged-stone-doom-v36-evidence-aware-shell-terra/cell/cell.json`,
`../../waymark-gateway/target/runs/staged-stone-doom-v37-evidence-aware-fairness-terra/cell/cell.json`,
and
`../../waymark-gateway/target/runs/staged-stone-doom-v38-evidence-aware-advisory-terra/cell/cell.json`.

### Typed environment transitions

An absent command is not another search result. The visible stage-control
library now admits an `ensure_command` action only for unresolved findings
whose evidence contract explicitly names that tool:

```json
{
  "tool": "ensure_command",
  "input": {
    "command": "target-cc",
    "provision": {"argv": ["pkg-tool", "install", "target-cc-package"]}
  },
  "for_field": "toolchain"
}
```

The action performs check, optional provisioning, and verification as one
runtime-owned transition. Its outcome distinguishes `capability_ready` from
`capability_absent` and retains a bounded `environment_transition` record plus
verification evidence. Omitting `provision` is a typed absence probe; providing
it makes the environment mutation explicit and auditable.

This library construct does not grant package-install authority. The model
could already request the same command through `run_complete`; Gateway policy
still admits or denies it. The improvement is semantic: the harness declares
that environment mutation is an allowed way to satisfy this particular
finding, and the runtime verifies the postcondition without another model
round. A local canary covers absent, applied, verified, and already-present
states. In the frozen Doom comparison, the model selected `ensure_command`,
requested the correct cross-compiler package, and received a verified
`/usr/bin/mips-linux-gnu-gcc` path in one action. The finding then resolved with
`runtime:action:11:ensure_command` provenance.

That cell still failed inspection: four source-layout probes and five backend
probes delayed the transition until action 11, leaving VM ABI and derived
startup strategy unacquired. The result supports the transition construct but
not the overall schedule. It also exposed and fixed one deterministic recovery
case: if an action resolves a retained field and redundantly probes that same
field, keep the proven resolution and discard the redundant observation rather
than aborting the workflow.

Artifacts:
`../../waymark-gateway/target/runs/staged-stone-doom-v39-environment-transition-terra/cell/cell.json`
and
`../../waymark-gateway/target/runs/staged-stone-doom-v40-environment-transition-recovery-terra/cell/cell.json`.

```stone
def repair_output(step):
    return run(["sh", "-c", "printf ready > artifact.txt"])

@stage(
    evidence=file_nonempty("artifact.txt"),
    repair=repair_output,
    max_attempts=1,
)
def build_artifact(step):
    return run(["sh", "-c", "exit 7"])

report = workflow_run(workflow("build-artifact", build_artifact))
emit(report)
```

The failed action does not complete the stage. The repair creates the artifact,
the evidence check proves it, and only then does the workflow complete.

## Boundary

This is a control-flow primitive, not a general workflow service:

- Waymark retains authority over effects, resources, transactions, and traces.
- Handlers may call normal Stone and Gateway effects.
- Evidence references are compact claims, not archived logs or artifact bytes.
- Stages run in order, with `on_fail` to go back and `when` to skip. Jumping
  forward and parallel stages are not provided.
- Durable restart, parallel stages, and declarative effect records are future
  extensions.

## Validation

The runtime suite covers repair-required completion, unmet evidence despite
successful actions, lambda handlers with pre-satisfied skipping, immutable
stage-scoped patches and collision rejection, malformed satisfied evidence,
checkpoint policy validation, pre-satisfied checkpoint skipping, and explicit
unavailable-plane reports. The checked-in
[`typed_evidence_workflow.stone`](../examples/scripts/typed_evidence_workflow.stone)
is the standalone model-free canary.

The Gateway repository's `smoke-stone-stage-checkpoint.sh` is the end-to-end
checkpoint canary. It proves creation after fresh evidence, opaque report
metadata, exclusion of later workspace and memory pollution, reusable sibling
forks, selected-child acceptance, restore, and parent-owned cleanup.
`smoke-stone-forkable-environment.sh` separately proves immutable-image
resolution, opaque generation reporting, child rematerialization without an
image argument, workspace isolation, conservative mutable-child join
rejection, and cleanup.

A matched three-pair live-model experiment found both the callback kernel and
`@stage` syntax correct on all first drafts. The syntax reduced mean generated
source from 558 to 307 bytes and from three to two function definitions with no
repair attempts. See
[Stone Stage Syntax Authorship Experiment](STONE_STAGE_SYNTAX_AUTHORSHIP_EXPERIMENT.md).

An official Caffe mechanism cell then exercised the complete repair pattern:
the first continuation built Caffe, sealed a repairable post-build frontier,
and failed at an intentionally defective runtime-bundling stage. A second
continuation restored that frontier, reported the build stage
`already_satisfied`, applied one `workflow_patch`, and passed the fresh-container
verifier. The run used zero model calls, left zero open checkpoints or
transactions, and recorded reward `1.0`. This validates the control primitive,
not yet LLM patch-synthesis reliability or a stable task success rate.

The later V35-V37 sequence tested model-selected candidates. The first typed
selection failed because the projected observation omitted an applicability
fact. Bounded fallback rejected it by stage evidence, restored the same
post-build checkpoint, and tried the remaining candidate without replaying the
build. A second failure showed that evidence must measure the saved artifact
rather than a nearby in-training state. After that boundary was corrected, all
six official checks passed. This is concrete support for typed,
evidence-gated exploration, still limited to one task family.
See
[Caffe Bounded Stage Exploration Experiment](../../waymark-gateway/docs/CAFFE_BOUNDED_STAGE_EXPLORATION_EXPERIMENT.md).

The next official cell lowered that search to the unchanged visible
`bounded_attempt_explore.stone` library. It rejected the same lexical candidate,
reused the post-build frontier for the inode candidate, and passed all six
checks. This validated transfer of the library control and exposed the
frontier typing gap. The subsequent semantic-frontier canary closed that
authoring gap: the same `attempt_branch` call passed for a parent-owned
checkpoint and a retained failed-owner checkpoint, with authoritative cleanup
and zero leaked transactions or checkpoints. See
[Caffe Bounded-Explore Library Experiment](../../waymark-gateway/docs/CAFFE_BOUNDED_EXPLORE_LIBRARY_EXPERIMENT.md).

A later task-shaped canary passed the full visible library through both
frontier origins. Each path rejected one candidate, reused the same checkpoint,
accepted the second, and admitted the same required-memory projection to both
workers. This closes the library-level frontier gap: task policy no longer
needs to know whether the runtime will fork a current parent or restore a
retained repair checkpoint.

`explore_frontier(...)` now owns the supplied frontier for the duration of that
bounded search and calls `semantic_frontier_release(...)` after either
acceptance or exhaustion. Release is idempotent, changes the nominal
capability's status to `released`, and prevents later branches. Matched live
cells covered parent and retained origins with both terminal outcomes; all four
had no active checkpoint before root cleanup. Gateway verifies that the
attached releaser is the owner or the retained owner's direct parent.

Semantic frontiers also have evaluation-scope cleanup. After automatically
closing open child scopes, Stone releases every frontier that was not already
released explicitly. This covers parseable programs that exit through `fail`
or another runtime exception after sealing a frontier. The original program
error remains primary; a failed release is attached as a related cleanup error.
Diagnostics distinguish `explicit` from `evaluation_cleanup` release and count
automatically released values.

The scoped-resource follow-up makes ownership visible in ordinary Stone.
`with semantic_frontier(...) as frontier:` releases the checkpoint at that
boundary, while `with scope:` performs checked cancel-then-join cleanup.
Nominal methods lower to the existing kernel operations. The first authorship
run failed because Stone unexpectedly hid bindings after `with`; after adopting
Python block visibility, scoped syntax passed 3/3 first responses with no
repairs and was slightly smaller than typed-functional control. Resources are
closed at exit, but their handles and evidence remain visible for finalization.

Restricted `async def`/`async with`/`await` syntax also passed 3/3 without
repairs. It currently marks blocking attempt effects and did not improve on the
synchronous scoped form, so it remains experimental rather than a general
async runtime. See
[Scoped Attempt Resources Experiment](STONE_SCOPED_ATTEMPT_RESOURCES_EXPERIMENT.md)
and [Async Attempt Control Experiment](STONE_ASYNC_ATTEMPT_CONTROL_EXPERIMENT.md).
