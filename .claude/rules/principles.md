# Principles

Earlier entries win over later ones. IDs are never reused.

- **P1 Acknowledged data over availability:** when a start, a write, or a cleanup could lose data the server has acknowledged, refuse it and say how to save the data. Reads keep answering where that is safe, and label what is missing.
- **P2 Secrets and user text over diagnosability:** never put credentials, passages, or candidate text into logs, error messages, metric labels, or `Debug` output, even when it would make a failure easier to diagnose. Name the rule, position, or id instead.
- **P3 Ask when the behavior is unsettled:** when docs, tests, and earlier answers do not settle the correct behavior, ask the user if it touches data loss, refusing a start or a write, or a public contract (API, CLI, configuration, file format). Decide the rest and state the reason in the PR.
- **P4 The single server stays unaffected:** when a safeguard for replication or the router would slow down a server that does not use them, or add a way for it to fail, limit the safeguard to servers that do.
- **P5 Correct design over compatibility:** when an old API, setting, or format stands in the way of the right design, break it. Always leave a way to carry data stored by a released version into the new one.
- **P6 The LLM is the client:** when an LLM and a human reader need different response shapes or wording, fit the LLM. Give operators theirs in logs, metrics, and the CLI.
- **P7 Drop what the text does not support:** when extraction cannot tell whether a fact is grounded in the source text, remove it and record the removal with its reason, even though recall falls.
- **P8 Never correct stored knowledge automatically:** when the server finds a contradiction, a spelling twin, or an outdated fact, report it as a candidate, however certain it is. Only an explicit write applies a correction.

## Adopted

- **Prove It Works:** before calling anything done, check the real artifact: run it and read the actual output. A proxy such as "it compiles" is not proof. Say what you could not check.
- **Fix Root Causes:** reproduce a defect first, fix the first wrong decision in the code, and look for the same fault elsewhere. A guard, retry, or swallowed error that hides it is not a fix.
- **Attack the Premise:** when two fixes that share an assumption have failed the same check, test the assumption before a third.
- **Smallest Change:** build what the requirement and observed use demand. Validate at the system boundary and trust the types inside it.
- **Subtract Before You Add:** remove what is dead or made redundant first, then build on what is left.
- **Migrate Callers, Then Delete:** when replacing something internal, move every caller and delete the old one in the same change. Internal code only: the HTTP and MCP contracts, the SDKs, and file formats follow P5.
- **Test Behavior, Not Implementation:** a test fails when what a user of the code can observe is wrong, and survives any other edit.
- **Derive Cases From the Requirement:** each test case comes from a line of the requirement or from real use. Name the cases left untested.
- **Explain the Number:** report a measurement with its run count, its spread, and what limits it.
- **One Change per PR:** split by what can be verified alone, and keep what a person has to judge (business rules, auth, money, personal data, irreversible operations) apart from the rest.
- **No Comments:** make code readable without them. Keep license headers, behavior forced from outside, tool directives, public API docs, trace references, and what the repository requires. Public API docs means the SDKs and the crate's public modules (`context`, `deadline`); doc comments on other items are not kept.
- **Type System Discipline:** make the compiler reject impossible states, mixed-up primitives, and unhandled variants.
- **Make Operations Idempotent:** every operation that changes state ends in the same correct state however often it runs and wherever the previous run stopped.
