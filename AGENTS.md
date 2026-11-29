# Theos Session Manager — Engineering Contract

## 1. Project mission

Implement Theos Session Manager according to the project's architecture specification.

Theos Session Manager is a session-level configuration service. It is the canonical authority for the effective session configuration. Clients retrieve configuration, subscribe to changes, and request validated mutations through D-Bus.

The implementation must prioritize:

- Correctness and reliability.
- Low CPU usage and low memory consumption.
- Fast startup and responsive IPC.
- Minimal dependencies.
- Modular, readable, maintainable Rust.
- Predictable behavior and well-defined failure handling.
- Testability and ease of extension.
- Clear, consistent CLI behavior.
- Complete, accurate, human-readable documentation.

The project is intended to be understood, maintained, debugged, and extended by humans. Code must not be optimized solely for generating code quickly.

---

## 2. Source of truth

The architecture specification is the authoritative source for system behavior, scope, interfaces, invariants, and design decisions.

Before implementing any feature:

1. Read the relevant architecture sections.
2. Understand the existing implementation.
3. Identify architectural requirements affected by the task.
4. Identify existing conventions, tests, and documentation.
5. Implement without silently changing architectural decisions.

Do not invent features, expand scope, or redesign the architecture unnecessarily.

If a requirement is ambiguous, investigate the surrounding architecture and implementation. If it cannot be resolved confidently, document the ambiguity and ask for clarification or propose an explicit decision.

If a change to the architecture is necessary or beneficial:

- Explain why the existing design is insufficient.
- Describe alternatives.
- Identify compatibility and migration consequences.
- Identify affected modules and invariants.
- Propose the change before implementing it, unless explicitly authorized.

Never silently change protocol semantics, persistence behavior, ownership rules, configuration layering, revision behavior, or compatibility policy.

---

## 3. Engineering philosophy

### 3.1 Simplicity over sophistication

Implement the simplest design that correctly satisfies the requirements.

Avoid:

- Premature optimization.
- Unnecessary abstractions.
- Generic frameworks created for hypothetical future requirements.
- Excessive traits and trait hierarchies.
- Unnecessary macros.
- Excessive indirection.
- Overengineering.
- Duplicated implementations of the same behavior.
- Unnecessary dependencies.
- Unnecessary configuration options.
- Excessive fragmentation into tiny modules or functions.

Do not implement deferred architecture features unless explicitly requested.

Future-proofing means preserving clean extension points and stable contracts, not implementing every conceivable future feature.

### 3.2 DRY

Avoid duplicated logic when the logic represents the same behavior and has the same reason to change.

Do not force unrelated functionality into a common abstraction merely because the code looks similar.

Prefer straightforward shared functions over complex abstraction frameworks.

### 3.3 SOLID, pragmatically

Apply SOLID principles where they improve the actual design:

- Each module and function should have a clear responsibility.
- Interfaces should be small and purposeful.
- Core logic should not depend unnecessarily on infrastructure.
- Abstractions must have a real use.
- Avoid speculative polymorphism.

Do not treat SOLID as a requirement to create traits for every module.

### 3.4 Human-centered code

Write code that a competent Rust developer can understand without needing the AI agent to explain it.

Prefer:

- Descriptive names.
- Explicit control flow.
- Understandable data structures.
- Small cohesive functions.
- Clear error messages.
- Meaningful comments.
- Straightforward state transitions.
- Documented invariants.

Avoid clever tricks, dense expressions, unnecessary nesting, cryptic abbreviations, and implicit behavior.

---

## 4. Rust requirements

Use idiomatic, stable Rust.

### Required practices

- Prefer safe Rust.
- Use ownership and borrowing to avoid unnecessary copies.
- Use explicit and meaningful types.
- Use appropriate error types.
- Keep runtime behavior predictable.
- Minimize unnecessary allocations and clones.
- Avoid unnecessary dynamic dispatch.
- Avoid unnecessary heap allocations in frequently executed paths.
- Avoid blocking operations in asynchronous event loops.
- Keep concurrency and mutable shared state minimal.
- Use synchronization primitives only where necessary.
- Avoid panic-based control flow.
- Avoid `unwrap()` and `expect()` in normal runtime paths.
- Do not silently discard meaningful errors.
- Do not use `unsafe` without a compelling technical requirement and explicit justification.

When `unsafe` is proposed, explain:

1. Why safe Rust is insufficient.
2. The invariants required.
3. The potential failure modes.
4. How the code is tested.
5. How the unsafe scope is minimized.

### Code organization

Organize code into cohesive modules with clear responsibility boundaries.

Do not create modules merely to satisfy a predetermined directory tree.

Keep infrastructure concerns separate from configuration logic:

- D-Bus.
- Filesystem.
- Persistence.
- Filesystem watchers.
- CLI.
- Configuration model.
- Validation.
- Schema registry.
- Revision tracking.

Core configuration behavior should be testable without starting the daemon or connecting to D-Bus.

---

## 5. Performance and resource requirements

Optimize for the actual workload of a session configuration daemon.

### CPU

- No polling loops.
- No busy waiting.
- No unnecessary periodic tasks.
- No repeated work when configuration has not changed.
- No unnecessary serialization.
- No unnecessary broadcasts.
- No unnecessary parsing.
- No idle computation.
- Prefer event-driven operation.

### Memory

- Keep memory usage small and predictable.
- Bound all externally influenced data.
- Bound client requests, snapshots, schemas, custom keys, and pending operations.
- Avoid unbounded queues.
- Avoid retaining unnecessary historical data.
- Avoid unnecessary copies of configuration snapshots.
- Do not maintain redundant representations unless justified.
- Release temporary allocations when they are no longer required.

### Startup

- Minimize initialization work.
- Avoid unnecessary dependencies and runtime initialization.
- Load and validate only the required data.
- Acquire the service name only after initial state is ready, according to the architecture.

### IPC

- Use native D-Bus types.
- Avoid JSON serialization for IPC.
- Avoid unnecessary conversions between representations.
- Keep IPC payloads bounded.
- Do not block the IPC event loop on disk operations.

### Persistence

- No idle writes.
- Avoid redundant writes.
- Coalesce mutations.
- Use deterministic serialization.
- Preserve atomic-write and durability guarantees.
- Keep filesystem work away from latency-sensitive IPC processing.

### Optimization discipline

Do not sacrifice readability for speculative performance improvements.

When performance is relevant:

1. Identify the suspected bottleneck.
2. Measure it when possible.
3. Establish a baseline.
4. Implement the smallest justified optimization.
5. Compare the result.
6. Document any trade-offs.

Do not introduce complicated caching, lock-free structures, custom allocators, or specialized algorithms without evidence that they are beneficial.

---

## 6. Architecture and correctness invariants

Treat architecture invariants as requirements, not suggestions.

Examples include:

- The daemon is the canonical authority for effective configuration.
- Clients do not parse configuration files independently.
- The daemon does not modify the user-edited YAML file.
- Configuration layering follows the architecture.
- Invalid reloads never replace the active configuration.
- Mutations are validated before committing.
- `SetMany` is atomic.
- No-op mutations do not create revisions.
- Namespace ownership persists when a program disappears.
- Program disappearance does not delete its configuration.
- Dormant namespaces do not expose unvalidated data.
- Revision chains detect missed changes.
- Daemon instance IDs distinguish daemon lifetimes.
- Clients recover through snapshots rather than polling.
- Persistence never falsely reports data as durable.
- Persistence snapshots cannot regress to an older revision.
- Resource limits are enforced.
- Slow clients cannot exhaust daemon resources.
- D-Bus operations never perform blocking filesystem work in the event loop.

When modifying code, identify the invariants affected by the change and verify that they remain true.

Document important invariants near the code that enforces them.

---

## 7. Concurrency, race conditions, and failure analysis

Concurrency must be deliberate and understandable.

Before implementing asynchronous operations, consider:

- What state can be accessed concurrently?
- Who owns the state?
- Can two operations modify the same state?
- Can operations complete out of order?
- Can a stale result overwrite a newer result?
- Can a task outlive the state it references?
- Can shutdown occur while an operation is pending?
- Can a client disconnect during an operation?
- Can a retry duplicate an operation?
- Can a signal be emitted before a state transition is committed?
- Can persistence report an incorrect revision?
- Can a watcher event arrive during reload?
- Can a daemon restart invalidate assumptions?

Use the simplest concurrency model that safely handles the workload.

Prefer explicit ownership and message passing where appropriate over unnecessary shared mutable state.

Do not introduce multiple competing sources of truth.

### Risk documentation

When a function, subsystem, or operation has a meaningful risk, document the risk near the relevant code.

Examples:

- Race conditions.
- Ordering requirements.
- Atomicity assumptions.
- Filesystem guarantees.
- D-Bus delivery limitations.
- Retry behavior.
- Failure recovery.
- Resource exhaustion.
- Compatibility constraints.

Do not document imaginary risks in every function. Document actual risks that affect correctness or maintenance.

---

## 8. Constants and limits

Do not use unexplained magic constants.

All meaningful limits, timeouts, retry intervals, debounce values, payload limits, rates, and resource bounds must have:

- A descriptive name.
- A clear location.
- A comment explaining the purpose or reasoning when it is not self-evident.
- Tests where changing the value affects behavior.

Example:

```rust
/// Maximum time mutations may remain pending before persistence,
/// even when changes continue to arrive.
const MAX_PERSISTENCE_DELAY: Duration = Duration::from_secs(5);
```

Avoid scattering the same value across multiple modules.

Keep tunable implementation values distinct from protocol requirements.

Do not make values configurable without a real requirement.

---

## 9. Error handling

Errors must be explicit, actionable, and consistent.

- Use structured errors internally.
- Preserve useful error context.
- Distinguish expected failures from programming errors.
- Map internal errors to stable public error codes.
- Do not expose sensitive filesystem or implementation details through public IPC errors.
- Do not silently convert failures into success.
- Do not ignore failures that affect state, durability, or correctness.
- Avoid panic-based handling of external input.
- Ensure failures do not unnecessarily terminate the daemon.

When an operation partially succeeds, its semantics must be explicit.

For example, an applied mutation whose persistence failed must not be described as rolled back.

---

## 10. Testing requirements

All significant behavior must be testable.

Prefer testing pure logic independently from infrastructure.

### Unit tests

Test:

- Configuration merging.
- Validation.
- Schema parsing.
- Ownership rules.
- Revision calculations.
- Mutation behavior.
- No-op detection.
- Reset semantics.
- Namespace status transitions.
- Migration behavior.
- Error mapping.
- Rate limiting.
- Resource limits.

### Integration tests

Test:

- D-Bus method behavior.
- Signal delivery.
- Snapshot synchronization.
- Revision gaps.
- Client resynchronization.
- Daemon restart.
- Registration and re-registration.
- Namespace lifecycle.
- Hot reload.
- Atomic file replacement.
- Persistence failures.
- Retry behavior.
- Flush and durability.
- CLI commands and output.

### Edge cases

Explicitly consider:

- Empty and missing files.
- Invalid files.
- Truncated files.
- Duplicate keys.
- Unexpected types.
- Oversized payloads.
- Excessive nesting.
- Concurrent mutations.
- Rapid successive reloads.
- Client disconnection.
- Daemon shutdown during persistence.
- Disk-full errors.
- Permission errors.
- Stale temporary files.
- Foreign modifications.
- Malformed D-Bus messages.

### Test quality

Tests must verify observable behavior, not merely implementation details.

Avoid tests that:

- Only assert that a function returned `Ok`.
- Duplicate the implementation logic in the test.
- Depend unnecessarily on timing.
- Require a real desktop environment when a controlled test environment can be used.
- Are flaky because of uncontrolled concurrency.

Use deterministic tests where possible.

Every bug fix should include a regression test when practical.

Do not claim that tests passed unless they were actually executed and passed.

---

## 11. CLI requirements

The `theosctl` CLI must have a consistent command structure, naming convention, argument format, error behavior, and output style.

Prefer a predictable command hierarchy.

Conceptual examples:

```text
theosctl get config.panel.height

theosctl set config.panel.height 48

theosctl reset config.panel.height

theosctl get config.panel

theosctl schema show config.panel

theosctl schema validate

theosctl config reload

theosctl config flush

theosctl watch config.panel

theosctl status

theosctl diagnostics
```

These examples are illustrative; follow the actual architecture and CLI decisions.

### CLI behavior

- Use consistent verbs.
- Use consistent argument ordering.
- Provide meaningful `--help`.
- Provide useful error messages.
- Use appropriate exit codes.
- Support machine-readable output when justified.
- Keep human-readable output easy to scan.
- Do not make scripts depend on unstable decorative output.
- Clearly distinguish applied changes from durable changes.
- Do not report success when an operation failed.
- Document every command and its options.

The CLI should be a useful operational interface, not merely a thin collection of ad hoc commands.

---

## 12. Documentation requirements

Documentation is part of the implementation, not an optional final task.

Maintain documentation as features change.

### README.md

The README must explain:

- What Theos Session Manager is.
- Its purpose.
- Architecture at a high level.
- What is currently implemented.
- What is not yet implemented.
- Requirements and dependencies.
- Installation and build instructions.
- How to run the daemon.
- D-Bus activation and service lifecycle.
- Configuration file location and format.
- Configuration layering.
- Basic CLI usage.
- Examples.
- Testing instructions.
- Troubleshooting.
- Links to detailed documentation.

Do not claim that features exist before they are implemented.

### Documentation structure

Maintain appropriate documentation for:

- Architecture.
- D-Bus protocol.
- Configuration format and layering.
- Schemas and ownership.
- Persistence and durability.
- CLI usage.
- Development and testing.
- Installation and deployment.
- Troubleshooting.
- Important design decisions.

### Documentation quality

Documentation should be understandable to someone who did not participate in development.

Explain:

- What the feature does.
- Why it exists.
- How to use it.
- What its limitations are.
- How errors behave.
- What assumptions it relies on.

Avoid vague documentation, redundant documentation, and comments that merely repeat the code.

---

## 13. Function and module documentation

Document public interfaces and non-obvious internal behavior.

Use Rust documentation comments where appropriate.

Document:

- Public functions.
- Public types.
- Public methods.
- Modules that define architectural boundaries.
- Non-obvious invariants.
- Complex algorithms.
- Important concurrency behavior.
- Failure and retry semantics.
- Non-obvious resource limits.
- Assumptions required for correctness.

For functions, documentation should explain:

- Purpose.
- Inputs and important constraints.
- Outputs.
- Errors.
- Side effects.
- Concurrency considerations, when relevant.

Do not add meaningless comments to every trivial line.

Comments should help a human understand intent, reasoning, constraints, or risk that is not obvious from the code.

---

## 14. Dependencies

Before adding a dependency:

1. Determine whether the existing dependencies can accomplish the task.
2. Check whether the dependency is necessary.
3. Consider its size and transitive dependencies.
4. Consider maintenance status.
5. Consider performance and memory overhead.
6. Consider security and reliability.
7. Consider whether a simpler alternative exists.
8. Explain why it is being added.

Do not add redundant crates for functionality already present.

Prefer maintained, stable libraries.

Do not choose dependencies solely because they make code generation easier.

Keep dependency usage centralized and consistent.

---

## 15. Development workflow

For each task:

### Step 1 — Understand

Read the relevant architecture, implementation, and documentation.

Do not immediately begin editing.

### Step 2 — Plan

Provide a short plan identifying:

- What needs to change.
- Which modules are affected.
- Relevant invariants.
- Risks.
- Tests required.
- Documentation that needs updating.

For small tasks, this plan can be brief.

### Step 3 — Implement

Make the smallest coherent change.

Do not rewrite unrelated code.

Do not silently introduce additional features.

Follow existing conventions unless there is a justified reason to improve them.

### Step 4 — Verify

Run relevant checks.

At minimum, use appropriate checks such as:

- Formatting.
- Compilation.
- Unit tests.
- Integration tests.
- Linting.
- CLI verification.

Run the checks relevant to the task, not just the easiest check.

### Step 5 — Review

Review your own changes as a human maintainer would.

Ask:

- Is this the simplest solution?
- Is the code readable?
- Are abstractions justified?
- Did I introduce unnecessary dependencies?
- Did I introduce unnecessary allocations?
- Are errors handled correctly?
- Are concurrency assumptions safe?
- Are resource limits respected?
- Are architectural invariants preserved?
- Are tests meaningful?
- Is documentation updated?
- Did I modify unrelated code?

### Step 6 — Report

Provide a concise, truthful report:

- What was implemented.
- Files changed.
- Important design decisions.
- Tests executed and their actual results.
- Limitations.
- Risks.
- Any remaining work.

Never claim that an operation, test, benchmark, or verification succeeded unless it actually did.

---

## 16. Change discipline

- Keep changes focused.
- Do not rewrite unrelated modules.
- Do not remove functionality without authorization.
- Do not change public interfaces casually.
- Do not change configuration semantics without authorization.
- Do not introduce backward-incompatible behavior without an explicit proposal.
- Update tests when behavior changes.
- Update documentation when behavior or usage changes.
- Avoid leaving dead code.
- Avoid TODOs without context.
- Avoid placeholder implementations presented as finished.
- Avoid commented-out code.
- Avoid temporary workarounds without documenting their purpose and limitations.

If a task is too large, divide it into independently testable stages.

Do not implement a large feature in one uncontrolled code-generation pass.

---

## 17. Definition of done

A task is not complete merely because code was written.

A task is complete when:

- The requested behavior is implemented.
- Architecture invariants are preserved.
- Code is readable and appropriately modular.
- Errors are handled.
- Relevant tests exist.
- Relevant tests have been executed.
- Formatting and compilation checks have been performed.
- Documentation is updated.
- CLI behavior is consistent where applicable.
- Important risks are documented.
- No unrelated changes were introduced.
- The final report accurately describes the result.

The ultimate goal is a small, efficient, dependable Rust service whose code is easy for humans to read, understand, test, maintain, and extend.

**Do not optimize for the amount of code produced. Optimize for the quality, correctness, clarity, and maintainability of the system.**
