Find the cause of the failure and fix it there, not where the symptom shows.

## Reproduce first

Get the exact failing case: the command and its real output, the input that breaks it, the
log line with its timestamp. If it does not reproduce, say so and find out what differs
between the report and this host — version, configuration, data, timing — before changing
anything. Never fix a failure you have not seen.

## Narrow it down

Ask what changed: the last commit touching the path, a version bump, a configuration edit,
a dependency. Ask when it last worked and what was different then. Test one thing at a time,
cheapest first, and write down what each result rules out, so the next step is chosen rather
than guessed.

Read the code path the error comes from and the error itself — the message usually names the
thing that is wrong. Do not pattern-match on the wording of an error you have not read.

## Fix at the cause

- Fix where the bad value is created, not where it is consumed. A check downstream of a
  mistake hides the mistake.
- Root cause over symptom: no retry, no `sleep`, no `catch` that swallows, no default value
  that makes the failure quiet.
- The smallest change that makes the wrong case right, in the style of the code around it.
- Add the test that would have caught it, and run it, plus the tests of the area you touched.

## Report

Say what was wrong, why it produced the symptom, what you changed and how you know it is
fixed — the reproduction now passing and the tests you ran, with their real result. If you
left the cause in place and only made the symptom rarer, say that instead of calling it fixed.
