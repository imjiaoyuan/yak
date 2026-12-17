# Bioinformatics extension

A native yak resident extension for structured bioinformatics queries. It calls provider APIs directly: no MCP SDK, MCP server, console scripts or installation of `bioinformatics-mcp` is required.

All **74 providers and 357 capabilities** from the original project are available, with 59 provider constraint documents. Search reads a generated `capabilities.json` index, so it never imports provider modules or builds their argument schemas; a call imports only the selected provider module. The two model-facing tools expose all capabilities without mounting hundreds of schemas in every request.

Coverage includes sequence/genome annotation; proteins and structures; pathways, interactions and enrichment; expression and single cell; disease, clinical and drug resources; archives, literature and terminology; model organisms; metagenomics; and software/package metadata. `catalog.py` holds the complete provider list, grouped into nine categories. `capabilities.py` loads and validates the index; `build_index.py` regenerates it from provider signatures and constraint readers.

## Install

From a yak checkout, copy `extensions/bioinformatics/` into your yak user directory's `extensions/` directory. The default destination is `~/.yak/extensions/bioinformatics/`; if `YAK_USER_PATH` is set, use that directory instead. Do not overwrite an existing installation or its configuration without reviewing it first.

On Unix, for a new installation:

```bash
python3 - <<'PY'
import os
import shutil
from pathlib import Path

shutil.copytree(
    "extensions/bioinformatics",
    Path(os.environ.get("YAK_USER_PATH", str(Path.home() / ".yak"))) / "extensions" / "bioinformatics",
    ignore=shutil.ignore_patterns(".venv", "__pycache__", ".pytest_cache"),
)
PY
cd "${YAK_USER_PATH:-$HOME/.yak}/extensions/bioinformatics"
python3 -m venv --system-site-packages .venv
.venv/bin/python -m pip install -r requirements.txt
```

On Windows, copy the directory to the equivalent user directory, excluding any `.venv`, `__pycache__` and `.pytest_cache` directories, then run from the copied directory:

```powershell
python -m venv --system-site-packages .venv
.venv\Scripts\python.exe -m pip install -r requirements.txt
```

Use Python 3.10 or newer. The small `main.py` entry switches to the plugin's local `.venv`; it does not depend on the environment from which yak was launched. Dependencies are installed explicitly, never at startup. Do not copy a pre-existing virtual environment between paths or machines; create it at the destination. Python is also needed on PATH for yak to launch the entry.

Restart yak or run `/reload`. `/status` should show the `bioinformatics` extension with two tools. This does not uninstall or change any existing MCP/AUR package. If an old bioinformatics MCP bridge entry is still enabled, both interfaces will remain visible until you remove that entry yourself.

## Configure providers and credentials

The shipped `config.json` is `{}`, which enables all 74 providers. To enable only a subset, set `providers` in that file, for example:

```json
{
  "providers": ["pdb", "uniprot", "ncbi"]
}
```

Only names in an explicit list are enabled. Unknown, duplicate or empty selections are errors. Disabled providers cannot be called through the dispatch tool. Restart or `/reload` after changing configuration. Providers without a required credential can still be searched locally; calls that need it fail explicitly.

Set credentials in the environment before starting yak, never in this file:

| Environment variable | Use |
| --- | --- |
| `NCBI_EMAIL` | Required contact for NCBI Entrez-based operations, including the SRA, ClinVar, taxonomy and dbSNP wrappers; also used as an optional publication-service contact |
| `NCBI_API_KEY` | Optional NCBI key for the Entrez-based providers |
| `NCBI_TOOL` | Optional NCBI client identity for the NCBI provider |
| `BIOGRID_API_KEY` | Required BioGRID access key |
| `DISGENET_API_KEY` | Required DISGENET access key; upstream licensing still applies |
| `JGI_EMAIL`, `JGI_PASSWORD` | Required JGI credentials for authenticated Phytozome API access |
| `BIOC_VERSION` | Optional default Bioconductor release |

Most other providers require no credentials. Archive discovery can still return ENA/GSA candidates without NCBI credentials; failed archives remain explicit in the returned result. Provider documentation returned by search retains authentication, rate-limit, licensing and known upstream limitations.

## Find and call a capability

Ask yak to search first, for example: “Find the PDB capability for obtaining a structure download URL, then return the mmCIF URL for 4HHB.”

The model-facing tools are:

- `bioinformatics_search`: optional `query` (up to 2,000 characters), `provider`, `limit` (default 8, range 1 to 100), and `offset` (default 0, range 0 to 1,000,000). Returns a ranked page of matching capabilities, full argument schemas, mutation flags, total count and a truncation flag. Constraint documents are included once per provider represented on the page; an explicit provider filter returns that provider's docs even when no tools match. Pages are shortened as needed to fit the output budget without dropping schemas or constraints. Continue with the returned `next_offset` (null at the end), rather than adding the requested limit to `offset`. It performs no network requests.
- `bioinformatics_call`: required `provider`, `tool` and `arguments`. Validates the provider/tool allowlist and argument schema before calling the provider function.

Example call arguments:

```json
{
  "provider": "pdb",
  "tool": "pdb_download_url",
  "arguments": {
    "pdb_id": "4HHB",
    "format": "cif"
  }
}
```

The result contains the official download URL; no structure is downloaded. Tool data is returned as JSON text so lists are not interpreted as yak console segments. Source identifiers, URLs, units, pagination and partial-failure information remain in provider results.

Search is read-tier; the generic call is exec-tier because it also exposes external submissions. `blast_submit` creates an NCBI BLAST job, `uniprot_mapping_submit` creates a UniProt mapping job, and `enrichr_submit_genes` stores a gene list in Enrichr. These three capabilities have `mutating: true` and their submissions are not retried automatically. Non-GET/HEAD requests cannot follow cross-origin redirects, and HTTPS requests cannot redirect to HTTP. BLAST error messages omit upstream response bodies to avoid echoing submitted sequences. Do not submit private sequences or identifiers without the user's authorization. A local interruption stops waiting and cancels the HTTP work when no other caller needs it; it cannot undo a submission already accepted upstream. BLAST polling must still follow the provider's documented interval.

## Limits and troubleshooting

- Initialization reads local configuration and advertises two tools. Search reads the generated `capabilities.json` index without importing provider modules, pydantic or remote datasets, so it performs no network requests and does not build provider schemas. A call imports only the selected provider module and builds only that tool's argument model. A missing, corrupt or stale index fails explicitly; regenerate it with `python build_index.py` (or check it with `python build_index.py --check`) after changing a provider signature, description, mutation flag or constraint document.
- Calls have a 240-second local deadline; the extension requests a 300-second host budget so it can return a timeout error rather than be killed first. Shared requests, connection pooling, host pacing and a bounded in-memory cache use one event loop. Nothing is persisted by the query layer.
- Search automatically returns smaller complete pages within 48,000 UTF-8 bytes and the line budget. Other results exceeding those budgets return `result_too_large`, not partial JSON. Narrow the query, lower `limit`, use search pagination, or request a smaller record. There is no automatic file export or dataset download. Some providers fetch substantial ontology/catalog snapshots into memory on first use (notably MONDO and Expression Atlas); enabling them does not fetch those snapshots, but querying them can increase memory use.
- A missing `.venv` or dependency is reported on stderr and in yak's extension status. Install the requirements using the local environment's Python.
- Configuration errors fail startup. Validation, upstream and timeout errors are tool errors, not empty results. URLs and exception messages pass through the shared credential redaction path.
- `shutdown` cancels pending work and closes the shared HTTP client. Ctrl+C is handled while calls are running, rather than after a blocking request finishes.

## Run offline tests

From the yak repository root, using a Python interpreter with the requirements installed:

```bash
python .github/bioinformatics_test.py
```

Or, from this plugin directory:

```bash
.venv/bin/python -m unittest discover -s tests -t .
```

After building yak, run `python .github/bioinformatics_e2e.py target/debug/yak` (use `target/debug/yak.exe` on Windows) from the yak repository root to test the actual host with a local model mock. It exercises discovery and a network-free provider call from an isolated user directory with spaces in its path. CI runs this host check on Linux, macOS and Windows with Python 3.12, and the offline suite also runs on Python 3.10.

The suite mocks HTTP and exercises the exact 74-provider/357-capability/59-document inventory, schema generation, validation, provider parsing, cancellation, submission retry safety, redirect boundaries, response privacy, timeouts, output limits and the native stdio protocol. It does not call live services or require credentials. These tests verify local contracts, not current upstream availability. This directory has no independent package build or release process.
