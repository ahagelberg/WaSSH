Cover the change with tests that would fail without it, and run them.

## Find the runner first

Read the project's manifest and its existing tests before writing anything: the runner, the
command that runs one test, the layout of a test file and the helpers already there. Use
them. A test that reinvents the harness is another thing to maintain.

## What to cover

Pin the behaviour the change adds or fixes, and the boundaries around it: empty input, one
item, many, the error path, a value that arrives twice, a resource that closes while work is
in flight. Prefer few tests that each prove a rule over many that walk lines.

A regression test must fail before the fix and pass after. Prove it: run it against the old
behaviour when you can (revert the hunk, or call the old path), and say what it reported.

## Rules that keep tests worth having

- No `sleep`, timeout or retry to paper over a race. Wait on an event, a condition or a
  channel, or the test tells you nothing about the code.
- Mocks only when unavoidable. A test that asserts against a mock of the thing under test
  passes when the thing is gone.
- Do not change production code to fit a test unless the code is wrong; if it is, say why.
- No network, no clock, no port numbers that collide with another run, no file path outside
  a temporary directory the test makes and removes.
- One assertion idea per test: when it fails, the name should say what broke.

## Report

Say which tests you added, where, and the exact command that ran them with its real result —
passed, failed, skipped, and the count. Never report a run you did not see. If something
could not be run, say what and why.
