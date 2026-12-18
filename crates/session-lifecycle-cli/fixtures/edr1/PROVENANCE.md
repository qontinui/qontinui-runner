# Provenance of the composer-witness fixtures

Source: qontinui-dev-notes `origin/main` at `be1e7d391423f0b78ad4cdef78a9a987d00d08e7`, under
`investigation-results/2026-10-28-agentic-process-session-lifecycle/experiments/` (lifecycle plan Phase 5, E-DR1, and Phase
4, E-CL1). Every file below was extracted byte for byte with `git cat-file blob`; the blob id is `git hash-object` of the
committed copy and equals the source blob.

## Copied verbatim from `E-DR1/`

| File here | Source path | Blob |
|---|---|---|
| `cleared.bin` | `E-DR1/fixtures/cleared.bin` | `f181ba35baff8934c475df85c65f1f39e876fd37` |
| `empty.bin` | `E-DR1/fixtures/empty.bin` | `2fb321a4f64211b7ac3c3b7b1511f9da0435310b` |
| `ml.bin` | `E-DR1/fixtures/ml.bin` | `1085fb5058204c867df3b27651f5bc56a07a6a6d` |
| `paste.bin` | `E-DR1/fixtures/paste.bin` | `c09edcf57b909bdd7ac732170fc1650f3a30b083` |
| `typed.bin` | `E-DR1/fixtures/typed.bin` | `0bb1f7d684ebbd8decc67f2f89382617e0613893` |
| `pane-4ee3883d-161f-4124-ac80-6486b7b9edfd.bin` | `E-DR1/fixtures/pane-4ee3883d-161f-4124-ac80-6486b7b9edfd.bin` | `2051600c3887959e63778d1cc1ea59613b79766a` |
| `pane-d1072be4-9c2c-4fd3-a06e-c135583d7dfd.bin` | `E-DR1/fixtures/pane-d1072be4-9c2c-4fd3-a06e-c135583d7dfd.bin` | `11e40aec9950c7fd290c68386b316f06683e954f` |
| `witness.py` | `E-DR1/witness.py` | `04aa9ed0a43fd40dfde229892013541f39189e3b` |

The `.bin` files are Claude Code 2.1.332 PTY streams captured on runner build `7764c4cd079b` / tree
`8e6296e0692b6a15a90b8401fe905f82d73c0d71` (`E-DR1/provenance.json`, blob `7cb42ef0afddce400bff5b9f346d01a532fdbf17`).
`fixtures/.gitattributes` marks them `binary`: the repository's `* text=auto eol=lf` would otherwise rewrite their CR LF pairs.

The 13 cells and 5 mutations in `src/witness/tests.rs` are `E-DR1/selftest.py` (blob
`6661c54d6ec15e180a9ba38998ca36e83dd676a6`); the red sets each mutation must produce are `E-DR1/selftest.out` (blob
`a23def3ea315f648d44c03f038701e2321691be9`).

## Generated here

- `golden.jsonl` — `gen_golden.py` run over the two `pane-*.bin` captures with the vendored `witness.py`, in a throwaway venv:
  Python 3.13.13, `pyte` 0.8.2, `wcwidth` 0.9.5 (recorded in the file's first, `meta`, line). 1822 readings: at every frame
  start and at the end of each capture, the full prefix, an anchored-truncated prefix and an unanchored-truncated prefix; the
  sampling rule is in `gen_golden.py`'s docstring. Regenerate with `python -I gen_golden.py > golden.jsonl`; any change to the
  file is a change to what the port is held to.
- `../ecl1/screens_at_echo.jsonl` — `../ecl1/extract_screens.py` over `E-CL1/inproc.jsonl` (blob
  `8bc57916ce3b90715f3c10794ca2bf6f8171a571`) and `E-CL1/holder.jsonl` (blob `f1dd771829cdf8f80d90926aede39b4828e65443`):
  each trial's `screen_at_echo` (the 12-line screen tail E-CL1's harness recorded when it confirmed the `/exit` echo), with
  its version, pane shape, hosting and geometry. All 60 recorded `echo_confirmed: true`.

The I1 allow-list seeds (`../../allowlist.toml`) cite `E-CL1/provenance.json` (blob
`dec15f3d73ac80edf732ccbc34598c31aff86d98`), `E-DR1/provenance.json` and `E-PT1.md` (blob
`c048c7c2ad4a9402b3b3239cdaa9b5f5921c113d`) at the same dev-notes commit.
