# Codex apply-patch

The parser, streaming parser, sequence matcher, line-ending handling and replacement algorithm in `src` derive from OpenAI Codex at commit `a68d0012f437afaee6e69b76f502a746cb943a36`. The modified files carry attribution headers. The upstream Apache license and notice accompany this crate. [Pinned source](https://github.com/openai/codex/tree/a68d0012f437afaee6e69b76f502a746cb943a36/codex-rs/apply-patch) · [License](LICENSE-CODEX) · [Notice](NOTICE-CODEX)

Verona resolves patch paths through the supplied execution environment and checks the session's read records before writing. The upstream matcher operates on those verified bytes. The library reports completed changes to its caller when a later operation fails. Inserted lines, and the ending added to an unterminated last line, take the file's most common line ending (ties go to `\n`, then `\r\n`) instead of the first one seen, to match the edit tool.

The parser and matcher unit cases come from the same revision. The JSON scenario fixture contains the upstream input files, patch and expected files for each of the 25 directories under `tests/fixtures/scenarios`. JSON strings preserve the source bytes, including CRLF and mixed line endings. The test runner prepares a Verona read record for each input file and compares the resulting directory tree.
