# Multilingual grammar implementation plan

**Goal** — Check selected writing and let the user review and apply a grammar correction in the language and dialect of the original.

**Architecture** — Use BroTypist's local writing-model inference and add a dedicated grammar request with a bounded JSON response. Start with a CLI pair that exercises checking and fixing independently of desktop permissions. Then integrate the same request into the resident worker and use the desktop engine's existing focus, selection, and verified replacement mechanisms.

## 1. Establish the local grammar contract

- Add `crates/brotypist/src/grammar.rs` to build a grammar-only prompt from explicitly supplied text. Include no background writing context or personalization. Ask the model for minimal edits and to preserve language, dialect, names, facts, tone, and line breaks.
- Use `[]` for no proposed correction and `["corrected text"]` for one complete replacement. Parse the entire response, preserve the original leading and trailing whitespace, and reject malformed or empty replacements and changes to line breaks. Start with a 500-Unicode-scalar input limit. Reject oversize text before inference so the model sees the complete input.
- In `providers.rs`, reuse the validated GGUF chat framing and add a grammar-specific output constraint and token budget. Keep the existing synonym and prediction budgets. Buffer grammar output until generation ends.
- Extend `process_client.rs` and `worker.rs` to carry the distinct grammar mode in the existing worker lifecycle for desktop integration.
- In `cli.rs`, implement `grammar check` (JSON status and optional proposal) and `grammar fix` (plain text, original bytes for no proposal). Use standard input and standard output so both are safe to script. Fail with a nonzero exit status and empty stdout when a response cannot be validated.
- Verify with `cargo test -p brotypist --lib --locked` and the installed Gemma 4 model. Check both subcommands, an already-correct case, over-limit input, and input whose outer whitespace is significant.

**Initial verification** — The Apple Silicon CLI and worker passed smoke tests with Gemma 4 E2B. The CLI proposed the expected corrections for one sample in each of the nine languages listed below and one mixed-language sample. Clean input, whitespace preservation, and over-limit rejection also passed. The model still supplied a tense for one ambiguous sentence. The desktop preview will let the user catch such changes before applying them.

## 2. Add automatic underlines and explicit apply on macOS

- Add the opt-in **Grammar & wording suggestions** switch to **Settings → General → Writing & Language**.
- After a typing pause, send only the active line in an eligible field to the existing resident worker. Ask for up to three exact text ranges with a grammar or wording label. Reuse paused, per-app, password, and composition gates and the general replacement capability.
- Use exact native range bounds for red grammar and green wording underlines. Open an anchored, nonactivating popup with the original and the proposed text when the user clicks a mark. Require Apply before changing text.
- Reuse general native replacement and verify the resulting text and caret. Exercise Unicode range conversion, stale and repeated clicks, disablement, cancellation, failed readback, and fields that support only appending or emoji replacement. Check prediction and synonym regressions through the existing suite.

**Initial macOS verification** — The owned AppKit smoke rasterized both underline colors, opened both popups, and confirmed that Apply targeted the current mark without taking keyboard focus. Runtime tests covered exact edit scope, stale clicks, disablement, and failed readback. The installed Gemma 4 E2B weights correctly separated grammar and wording in English and Brazilian Portuguese smoke samples, corrected a Spanish sample, and left a clean English sentence alone.

## 3. Validate language quality and backend support

- Evaluate the default model on fixed grammar errors and clean controls across English, Brazilian Portuguese, Spanish, French, German, Arabic, Hindi, Japanese, and Simplified Chinese. Add mixed-language, dialect, punctuation, proper-name, code, number, URL, and prompt-like text cases. Grade grammatical correctness, minimality, meaning and language preservation, false positives, and malformed responses. Record cold and warm timings separately from linguistic scores.
- Measure each supported GGUF model with the same corpus before claiming coverage. If quality is uncertain for a passage, the intended behavior is to abstain. Document measured languages and model limitations. A language-independent interface does not guarantee grammar accuracy for every language.
- Add loopback Ollama and OpenAI-compatible support after testing their chat endpoints and native model templates. Keep the schema and no-edit-on-error behavior for interrupted or invalid responses. Add mock server cases for truncation and structured-output failures, then verify with real local models.

**Phase 3 server backend status** — Added loopback Ollama (`/api/chat` with `format` JSON Schema and `keep_alive`) and OpenAI-compatible (`/v1/chat/completions` with strict `response_format` `json_schema`) support for both CLI grammar checking and desktop writing review (`providers.rs`, `grammar.rs`, `cli.rs`, `runtime/writing_review.rs`). Responses are buffered until explicit terminal completion, normalized to the canonical array contract with `#[serde(deny_unknown_fields)]`, and fail closed on truncation (`length`), unexpected EOF, refusals, `content_filter`, malformed JSON, or schema mismatches. Mock loopback server tests cover all paths; live verification against local Ollama/OpenAI-compatible model servers and the fixed 9-language corpus benchmark remain open.

## 4. Extend desktop support and document the feature

- Wire the preview and verified replace into Windows and Linux when the target can revalidate and replace the exact range. Keep CLI checking available where desktop replacement is unavailable. Use owned app fixtures before broadening compatibility claims, including separate X11 and Wayland evidence.
- Document the shortcut, what text is sent to the model, size limits, the review step, and per-platform support in `README.md`. Update `docs/rust-migration/parity.md` and the changelog once acceptance evidence exists.

**Phase 4 implementation status** — Added native non-activating writing-review underline strips and Apply/Dismiss review popups plus the canonical **Grammar & wording suggestions** settings control on Windows (`ui/windows_writing_review.rs`, `ui/windows_settings.rs`) and Linux X11 (`ui/linux_overlay.rs`, `ui/linux_settings.rs`, keeping Wayland popup-free and baseline AT-SPI fail-closed without atomic replacement). Documented CLI and cross-platform desktop scope, privacy limits, and review workflow in `README.md`. Live owned Windows/Linux writing-review fixture acceptance and release changelog entry remain gated on platform evidence.
