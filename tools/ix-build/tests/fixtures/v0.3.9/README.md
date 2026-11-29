The hold record was recorded on draco using the installed v0.3.9 binary:
commit `342a333abe9ecd11f6eba6f71ae32215e3936c9b`, ix-build package version
`0.2.0`, dirty=false. The policy is the v0.3.9 example policy, supplied explicitly
in a scratch directory. No host policy or queue was changed.

Capture commands (absolute scratch paths, both overrides always supplied):

```sh
ix-build queue pause --state /private/tmp/swm-515-recording/state --config /private/tmp/swm-515-recording/policy.json
ix-build status --state /private/tmp/swm-515-recording/state --config /private/tmp/swm-515-recording/policy.json
```

The hold fixture is the actual `state/queue-hold.json` output, unchanged.
Its `operator` reason intentionally keeps it active after the recorded deadline.
