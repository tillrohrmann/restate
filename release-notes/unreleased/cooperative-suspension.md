# Suspend idle invocations when the invoker runs out of concurrency slots

## New Feature

With `experimental_enable_cooperative_suspension = true`, a node that has used up
`worker.invoker.concurrent-invocations-limit` suspends invocations that only wait for a
result, for example a sleep, a call or an awakeable, as soon as another invocation
waits for a slot. Without this option, such an invocation keeps its slot until its
inactivity timeout (1 minute by default) fires.

Only invocations of SDKs that use service protocol v7 and report what they are waiting
for can be suspended this way. All other invocations behave as before. The option is
disabled by default.
