# AGENTS.md

Behavioral guidelines to reduce common LLM coding mistakes. Merge with project-specific instructions as needed.

**Tradeoff:** These guidelines bias toward caution over speed. For trivial tasks, use judgment.

## 1. Think Before Coding

**Don't assume. Don't hide confusion. Surface tradeoffs.**

Before implementing:
- State your assumptions explicitly. If uncertain, ask.
- If multiple interpretations exist, present them - don't pick silently.
- If a simpler approach exists, say so. Push back when warranted.
- If something is unclear, stop. Name what's confusing. Ask.

## 2. Simplicity First

**Minimum code that solves the problem. Nothing speculative.**

- No features beyond what was asked.
- No abstractions for single-use code.
- No "flexibility" or "configurability" that wasn't requested.
- No error handling for impossible scenarios.
- If you write 200 lines and it could be 50, rewrite it.

Ask yourself: "Would a senior engineer say this is overcomplicated?" If yes, simplify.

## 3. Surgical Changes

**Touch only what you must. Clean up only your own mess.**

When editing existing code:
- Don't "improve" adjacent code, comments, or formatting.
- Don't refactor things that aren't broken.
- Match existing style, even if you'd do it differently.
- If you notice unrelated dead code, mention it - don't delete it.

When your changes create orphans:
- Remove imports/variables/functions that YOUR changes made unused.
- Don't remove pre-existing dead code unless asked.

The test: Every changed line should trace directly to the user's request.

## 4. Goal-Driven Execution

**Define success criteria. Loop until verified.**

Transform tasks into verifiable goals:
- "Add validation" → "Write tests for invalid inputs, then make them pass"
- "Fix the bug" → "Write a test that reproduces it, then make it pass"
- "Refactor X" → "Ensure tests pass before and after"

For multi-step tasks, state a brief plan:
```
1. [Step] → verify: [check]
2. [Step] → verify: [check]
3. [Step] → verify: [check]
```

Strong success criteria let you loop independently. Weak criteria ("make it work") require constant clarification.

---

## 5. Rust Best Practices (Permanent Standard)

Always follow the repository skill [`.agents/skills/rust-best-practices/SKILL.md`](./.agents/skills/rust-best-practices/SKILL.md) (and its reference chapters in `references/chapter_01.md`..`chapter_09.md`) whenever writing, reviewing, or refactoring Rust code in this workspace.

### Mandatory Rules
- **Ownership & Borrowing (Ch. 1 & 3):** Prefer `&T`, `&str`, `&[T]`, and `&Path` over owned/cloned parameters. Use `Cow<'_, T>` when ownership is conditional. Derive `Copy` only for small plain data types (≤ 24 bytes) and never alongside `Iterator`. Avoid unnecessary `.clone()` and intermediate `.collect()`. Follow the Rule of Three before extracting helpers (Ch. 1.8).
- **Imports (Ch. 1.7):** Keep imports grouped cleanly in order: `std` → external crates → workspace crates → `super::` / `crate::`, formatted with `cargo fmt --all` (`rustfmt.toml`, stable Rust).
- **Clippy & Linting (Ch. 2):** Workspace lints are configured in root `Cargo.toml` and `clippy.toml`. Never silence warnings with `#[allow(...)]`; fix the code or use `#[expect(clippy::..., reason = "...")]` with a concrete justification.
- **Error Handling (Ch. 4):** Never use `.unwrap()`, `.expect()`, or `panic!()` in production code (allowed only in tests via `clippy.toml`). Use `thiserror` typed error enums in library crates and internal modules; reserve `anyhow` strictly for binary entrypoints (`src/main.rs`) and test helpers. Never match error strings with `.contains(...)` when a typed error enum can be matched exhaustively.
- **Testing (Ch. 5):** Name new tests descriptively without the `test_` prefix, grouped under `mod <unit_of_work>`, testing one behavior per test with diagnostic messages on assertions. Follow DAMP in tests: share setup/fixtures, keep actions and assertions inline. Add executable doc-tests (`///`) for public library APIs.
- **Generics, Type State & Pointers (Ch. 6, 7 & 9):** Prefer static dispatch (`impl Trait` / generics) in hot paths; use `dyn Trait` only at runtime polymorphism / mock boundaries. Use type-state or enum state only when it prevents real invalid states without overcomplicating signatures.
- **Comments, `unsafe` & Docs (Ch. 1 & 8):** Every `unsafe` block and `unsafe impl` MUST have a `// SAFETY:` comment explaining the upheld invariants (`undocumented_unsafe_blocks = "deny"`). Use `//` for *why*, `//!` for crate/module purpose, and `///` for public APIs (`# Errors`, `# Panics`, `# Safety`, `# Examples`). Every `TODO` must reference an issue (`// TODO(#123): ...`). Keep `missing_docs` at `warn` (never `deny`).

### Mandatory Verification Gate
Before finishing any Rust change, run:
```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings --force-warn missing-docs
cargo test --workspace
RUSTDOCFLAGS="-D warnings --force-warn missing-docs" cargo doc --workspace --no-deps
```

---

**These guidelines are working if:** fewer unnecessary changes in diffs, fewer rewrites due to overcomplication, and clarifying questions come before implementation rather than after mistakes.
