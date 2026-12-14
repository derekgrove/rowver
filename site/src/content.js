// Verified RowVer 15.1.1 technical content, real CLI outputs, binary layout,
// and benchmark numbers — written in plain, direct language matching README & docs.

export const RELEASE = Object.freeze({
  version: '15.1.1',
  format: 15,
  license: 'MIT',
  links: {
    gitlab: 'https://gitlab.cern.ch/dgrove/rowver',
    releases: 'https://gitlab.cern.ch/dgrove/rowver/-/releases',
    pypi: 'https://pypi.org/project/rowver/',
    cratesRowver: 'https://crates.io/crates/rowver',
    cratesRvr: 'https://crates.io/crates/rvr',
    cratesRecipe: 'https://crates.io/crates/rvr-recipe',
    linuxTarball: 'https://gitlab.cern.ch/api/v4/projects/dgrove%2Frowver/packages/generic/rvr/15.1.1/rvr-15.1.1-x86_64-linux.tar.gz',
    macosTarball: 'https://gitlab.cern.ch/api/v4/projects/dgrove%2Frowver/packages/generic/rvr/15.1.1/rvr-15.1.1-macos.tar.gz',
  },
  hepCrates: [
    { name: 'hep-root', url: 'https://crates.io/crates/hep-root' },
    { name: 'hep-columns', url: 'https://crates.io/crates/hep-columns' },
    { name: 'voms-proxy', url: 'https://crates.io/crates/voms-proxy' },
    { name: 'wlcg-doors', url: 'https://crates.io/crates/wlcg-doors' },
    { name: 'grid-trust', url: 'https://crates.io/crates/grid-trust' },
  ],
});

export const LEDGER_METRICS = Object.freeze([
  {
    figure: '19.85 ms',
    metric: 'Local .rvr read',
    detail: '219× faster than local uproot on Run 3 skims (4.35 s); pays back pressing in 1.1 runs',
    ref: '1',
  },
  {
    figure: '525×',
    metric: 'Vs. remote XRootD',
    detail: '17.59 ms local .rvr against 9.24 s remote uproot on 1.0M NanoAOD (pays back in 1.1 runs)',
    ref: '1',
  },
  {
    figure: '58.86 MB',
    metric: '50 EOS samples in one file',
    detail: '34.30 GB of Run 3 MC pressed into one .rvr; opens on EOS in 3.40 ms instead of 10–18 s',
    ref: '2',
  },
  {
    figure: '8.67%',
    metric: 'Read over the wire',
    detail: 'Pressing a 184.8 GB Run 2 study (32 files) transfers 16.0 GB over WebDAV into 302.5 MB',
    ref: '3',
  },
]);

export const BENCHMARK_SCENARIOS = Object.freeze([
  {
    id: 'local-skim',
    label: 'Run 3 skim (local NVMe)',
    subtitle: '912k events in → 440.6k kept · 7+1 columns · Apple M5 NVMe · warm median of 10 runs',
    callout: '219× faster per read — pays back the 4.76 s press after 1.1 iterations.',
    rows: [
      { name: 'RowVer .rvr (8 threads)', ms: 19.85, note: '35.50 MB · zero-copy NumPy / Awkward', highlight: true },
      { name: 'awkward.from_parquet (8t)', ms: 31.45, note: '36.26 MB · C++ Arrow reader' },
      { name: 'Arrow IPC (LZ4, mmap, 8t)', ms: 149.87, note: '62.50 MB · PyArrow to Awkward' },
      { name: 'Parquet zstd-1 (PyArrow → ak)', ms: 174.37, note: '36.26 MB · dictionary tuned' },
      { name: 'ROOT / uproot (5 workers)', ms: 4349.0, note: '12.60 GB across 5 .root files' },
    ],
  },
  {
    id: 'wan-nano',
    label: 'NanoAOD 1.0M (WAN)',
    subtitle: '1.0M events in → 217.9k kept · 21 stored + 2 derived cols · M5 laptop vs. FNAL dCache',
    callout: '525× faster than reading over XRootD — pays back the 10.50 s press after 1.1 iterations.',
    rows: [
      { name: 'RowVer .rvr (local, 8t)', ms: 17.59, note: '15.62 MB · pressed over HTTP byte-ranges', highlight: true },
      { name: 'awkward.from_parquet (local)', ms: 18.51, note: '16.45 MB · local NVMe' },
      { name: 'Arrow IPC (LZ4, local)', ms: 140.21, note: '36.64 MB · local NVMe' },
      { name: 'ROOT / uproot (local NVMe)', ms: 723.88, note: '2.56 GB · ProcessPool' },
      { name: 'ROOT / uproot (WAN XRootD)', ms: 9236.37, note: '2.56 GB · read remotely every run' },
    ],
  },
  {
    id: 'condor-rdf',
    label: 'HTCondor vs. C++ ROOT 6.38',
    subtitle: '1.21M Run 3 skim (19.60 GB, 12 files) · 8-core LPC Condor worker (Xeon E5-2670 v3)',
    callout: '32.6× faster than compiled C++ RDataFrame over XRootD; 4.5× faster than local RNTuple.',
    rows: [
      { name: 'RowVer .rvr (8 threads)', ms: 106.38, note: '48.37 MB · pressed in 10.90 s on Condor', highlight: true },
      { name: 'ROOT 6.38 C++ RNTuple (local)', ms: 475.16, note: '49.44 MB · compiled RDataFrame (8t)' },
      { name: 'ROOT 6.38 C++ RDataFrame (XRootD)', ms: 3460.0, note: '19.60 GB · Layer-1 remote skim' },
    ],
  },
]);

export const FORMAT_PARTS = Object.freeze([
  {
    id: 'magic-head',
    label: 'magic',
    bytes: '8 B',
    range: 'byte 0..7',
    widthPct: 11,
    hex: '89 52 56 52 0D 0A 1A 0A',
    title: 'Opening magic (8 bytes)',
    summary:
      'Follows the PNG convention (`\\x89RVR\\r\\n\\x1a\\n`). Its high byte, CR/LF, and Ctrl-Z catch transfers that strip the eighth bit or rewrite line endings.',
    facts: [
      'Repeated in the last 8 bytes, so a truncated file fails immediately on open',
      'Every array offset (`at`) counts from byte 8',
      'Readers check the first 8 bytes and last 12 bytes before reading anything else',
    ],
  },
  {
    id: 'arrays',
    label: 'compressed arrays',
    bytes: 'byte 8 .. S−12−L',
    range: 'contiguous, no gaps',
    widthPct: 43,
    hex: '28 B5 2F FD ... [byte-shuffled zstd lanes] ... [chunk table]',
    title: 'Compressed columnar arrays',
    summary:
      'Each column is compressed on its own in sample-aligned chunks (65,536 rows by default; no chunk spans two samples). Multi-byte numbers are byte-lane shuffled before Zstd framing, and jagged columns of the same collection share one offsets array.',
    facts: [
      'Two built-in arrays — `sample` (`i4`) and `entry` (`i8`) — tie every row back to its ROOT tree',
      'Shared jagged offsets save 12.01 MB across Muon, Electron, and Jet branches on Run 3 NanoAOD',
      'Per-chunk offset and SHA-256 tables allow parallel decode and targeted row slices',
    ],
  },
  {
    id: 'header',
    label: 'JSON header',
    bytes: 'L bytes (UTF-8)',
    range: 'byte S−12−L .. S−13',
    widthPct: 26,
    hex: '{"rowver":15,"data":{...},"made":{...},"derived":{...}}',
    title: 'Plain UTF-8 JSON header',
    summary:
      'Uncompressed JSON placed at the end of the file. One read gives every column offset, axis range (`lim`, `nice`), checksum, and the full text of the study that made it — and adding columns or tool metadata appends in place without copying existing arrays.',
    facts: [
      'Opens in ~1.2 ms locally or 3.4 ms on EOS regardless of file size',
      'Top-level keys: `rowver`, `data`, `made`, optional `derived`, `signature`, and any `<tool>` key',
      '`rvr empty` strips the arrays and keeps this exact header (~61–341 kB)',
    ],
  },
  {
    id: 'length',
    label: 'length L',
    bytes: '4 B',
    range: 'u32 little-endian',
    widthPct: 10,
    hex: 'DE 1B 00 00   (L = 7,134 bytes in tiny.rvr)',
    title: 'Header length (u32 LE)',
    summary:
      'Four-byte little-endian integer directly before the closing magic. A reader seeks to `file_size - 12`, checks the magic, reads `L`, and jumps straight to byte `S - 12 - L`.',
    facts: [
      'No scanning needed to read metadata or compare two files',
      'In-place updates write new arrays over the old tail and append a new header',
      'An interrupted in-place update rolls back on the next `rvr` command',
    ],
  },
  {
    id: 'magic-tail',
    label: 'magic',
    bytes: '8 B',
    range: 'byte S−8 .. S−1',
    widthPct: 10,
    hex: '89 52 56 52 0D 0A 1A 0A',
    title: 'Closing magic (8 bytes)',
    summary:
      'Matches the opening 8 bytes so a file cut short during a copy or write is caught before the header is parsed.',
    facts: [
      'Fetched with length `L` in a single 12-byte read at the end of the file',
      'Backed by `data.sha256`, `made.sha256`, and optional Ed25519 `signature`',
      'Lets `rvr diff` compare two studies column by column from headers alone in ~6 ms',
    ],
  },
]);

export const HEADER_KEYS = Object.freeze([
  {
    key: 'data',
    badge: 'What the buffer holds',
    desc: 'Row count, contiguous sample slices, source files, column offsets/types/ranges (`lim`, `nice`, `vals`), per-sample SHA-256 digests (`by_sample`), and per-sample `sample_cols`.',
    snippet: `"data": {
  "rows": 2248, "chunk_rows": 65536,
  "samples": [
    {"name": "GluGluToHToTauTau", "rows": 948},
    {"name": "VBF_HToTauTau",     "rows": 1300}
  ],
  "cols": [
    {"name": "MET_pt", "kind": "f4", "at": 23103, "size": 8007,
     "sha256": "8fc683ad…", "lim": [0.34, 373.68], "nice": [0.33, 380.0]},
    {"name": "Muon_pt", "kind": "jagged",
     "offsets": {"at": 39818, "size": 1595},
     "content": {"kind": "f4", "count": 2713, "at": 41413, "size": 9713}}
  ],
  "sha256": "f4e283d4…"
}`,
  },
  {
    key: 'made',
    badge: 'How it was pressed',
    desc: 'The full text of `recipe.toml`, `samples.toml`, and `samples.lock`, the `rvr` version and git commit, the event selection rule, and every input file ROOT UUID and entry count.',
    snippet: `"made": {
  "study": "higgs_tautau",
  "built": "2026-11-04T17:59:21Z",
  "by": "rvr 15.1.1",
  "toolchain": {
    "program": "rvr", "version": "15.1.1", "rowver": "15"
  },
  "recipe":  {"sha256": "fcc933cd…", "text": "…recipe.toml…"},
  "samples": {"sha256": "…",         "text": "…samples.toml…"},
  "lock":    {"sha256": "…",         "text": "…samples.lock…"},
  "sha256": "79bdb805…"
}`,
  },
  {
    key: 'derived',
    badge: 'Evaluated on demand',
    desc: 'Columns stored only as checked expressions — 0 bytes of array data on disk. Evaluated in parallel using pinned `libm` when read, and checked against their header SHA-256.',
    snippet: `"derived": {
  "columns": [
    {
      "name": "log_mass",
      "expression": "log(mass)",
      "kind": "f4",
      "sha256": "e3d0b1bc…",
      "lim": [-1.55, 8.19],
      "nice": [-1.6, 8.2]
    }
  ]
}`,
  },
  {
    key: 'signature',
    badge: 'Ed25519 signature',
    desc: 'Written automatically once you run `rvr key new`. Lets anyone verify who pressed the file and that neither the arrays nor the study metadata changed since.',
    snippet: `"signature": {
  "ed25519": "f98735df…",
  "key": "61eaab12…",
  "sha256": "5f30078d…"
}`,
  },
  {
    key: '<tool>',
    badge: 'Your own tool key',
    desc: 'Any script, notebook, or plotting tool can keep JSON state under its own top-level key (`rvr tool FILE KEY --set`). Outside checksums and signatures; preserved by every writer.',
    snippet: `"plots": {
  "bins": {"MET_pt": [0, 400, 40]},
  "luminosity_fb": 138.0,
  "note": "Kept intact across rvr empty, refill, and derive"
}`,
  },
]);

export const WORKFLOW_STEPS = Object.freeze([
  {
    num: '1.',
    step: 'Start a study',
    cmd: 'rvr new higgs_tautau',
    title: 'Write samples.toml and recipe.toml',
    summary:
      'Creates a ready-to-run study using two public CMS Open Data Higgs→ττ samples (no grid proxy needed). `samples.toml` lists what to read; `recipe.toml` declares cuts, stored branches, totals, and derived columns.',
    fileLabel: 'higgs_tautau/recipe.toml',
    code: `format = "rvr-recipe"
version = 1
title = "higgs_tautau"

[define]
good_muon = "Muon_tightId and Muon_pfRelIso04_all < 0.15 and Muon_pt > 20 and abs(Muon_eta) < 2.1"
good_tau  = "Tau_idDecayMode and Tau_idIsoTight and Tau_idAntiMuTight and Tau_pt > 20 and abs(Tau_eta) < 2.3"

[keep]
trigger     = "HLT_IsoMu17_eta2p1_LooseIsoPFTau20"
a_good_muon = "count(good_muon) >= 1"
a_good_tau  = "count(good_tau) >= 1"

[columns]
branches = ["run", "luminosityBlock", "event", "PV_npvs", "MET_pt", "MET_phi", "Muon_pt", "Muon_eta", "Tau_pt", "Tau_eta", "Jet_pt"]

[totals]

[derived]`,
  },
  {
    num: '2.',
    step: 'Pin inputs',
    cmd: 'rvr samples resolve samples.toml',
    title: 'Resolve inputs into samples.lock',
    summary:
      'Finds every input file without reading events yet. Writes `samples.lock` with each file size, Adler-32 digest, ROOT UUID, and entry count so `rvr press` refuses inputs that changed underneath you.',
    fileLabel: 'terminal',
    code: `$ rvr samples resolve samples.toml
  ok    GluGluToHToTauTau          1 file    196.5 MB   all 476,963 events
  ok    VBF_HToTauTau              1 file    231.8 MB   all 491,653 events

2 samples, 2 distinct files, 428.4 MB in 1.6 s.
Wrote samples.lock (0.0 MB).`,
  },
  {
    num: '3.',
    step: 'Press',
    cmd: 'rvr press --events 50000',
    title: 'Press the kept events into one .rvr file',
    summary:
      'Checks every expression before opening a single file, reads only the branches named in the recipe over HTTP byte-ranges, writes one compressed `.rvr` file, and prints the cut flow.',
    fileLabel: 'terminal',
    code: `$ rvr press --events 50000
Pressing 2 samples, 2 files, 100,000 entries, 2 at a time:
  1/2       50,000 entries        948 kept   GluGluToHToTauTau.root
  2/2       50,000 entries      1,300 kept   VBF_HToTauTau.root
Read 100,000 entries; kept after each cut:
  trigger                                8,590
  a_good_muon                            6,650
  a_good_tau                             2,248
Wrote higgs_tautau.rvr (2,248 rows, 11 columns, 0.2 MB) in 2.8 s.`,
  },
  {
    num: '4.',
    step: 'Check & reproduce',
    cmd: 'rvr validate && rvr reproduce',
    title: 'Verify checksums or re-press from the file alone',
    summary:
      'Anyone holding only `higgs_tautau.rvr` can check every array digest with `rvr validate`, compare two files with `rvr diff`, or unpack and press the exact same study again with `rvr reproduce`.',
    fileLabel: 'terminal',
    code: `$ rvr validate higgs_tautau.rvr
higgs_tautau.rvr: valid, 2,248 rows, 11 columns, read 100,000 of 968,616 entries, not signed

$ rvr reproduce higgs_tautau.rvr
Wrote higgs_tautau.reproduced/ with recipe.toml, samples.toml and samples.lock.
Comparing the two with rvr diff:
The headers show no difference in rows, samples, labels, columns, derived columns, by_sample or sample columns.`,
  },
  {
    num: '5.',
    step: 'Read in Python',
    cmd: 'import rowver',
    title: 'Read columns directly as NumPy or Awkward',
    summary:
      'The `rowver` package wraps the same Rust reader as `rvr`. Flat columns return zero-copy NumPy arrays, jagged lists return Awkward arrays, and you can slice one sample or stream chunk blocks.',
    fileLabel: 'analysis.py',
    code: `import rowver

with rowver.open("higgs_tautau.rvr") as f:
    met   = f["MET_pt"]                         # NumPy float32 (zero-copy)
    muons = f["Muon_pt"]                        # Awkward jagged array
    ggh   = f.arrays(["MET_pt", "Muon_pt"], sample="GluGluToHToTauTau")
    df    = f.to_pandas(["MET_pt", "PV_npvs"])  # pandas DataFrame

    # Stream in fixed-size chunk blocks for very large studies:
    for block in f.blocks(["MET_pt", "Jet_pt"], rows=262_144):
        pass`,
  },
]);

export const INSTALL_TABS = Object.freeze([
  {
    id: 'pip',
    label: 'pip (Python)',
    badge: 'Recommended · Python 3.11+',
    note: 'Installs both the `rowver` Python package and the `rvr` command. `[all]` adds Awkward, pandas, and pyarrow; `pip install rowver` needs only NumPy.',
    command: `pip install "rowver[all]"
rvr --version`,
  },
  {
    id: 'linux',
    label: 'Linux binary',
    badge: 'x86_64 · glibc 2.28+ (EL8/EL9, lxplus, LPC)',
    note: 'Standalone `rvr` binary with no Python or Rust required. Add `~/bin` to `PATH` in `~/.bashrc` to run `rvr` anywhere.',
    command: `mkdir -p ~/bin && cd ~/bin
curl -sL ${RELEASE.links.linuxTarball} | tar xz
~/bin/rvr --version`,
  },
  {
    id: 'macos',
    label: 'macOS binary',
    badge: 'Universal2 · Apple Silicon & Intel',
    note: 'One universal binary for both chips. Downloaded with `curl` it opens as-is; a browser download needs `xattr -d com.apple.quarantine rvr`.',
    command: `mkdir -p ~/bin && cd ~/bin
curl -sL ${RELEASE.links.macosTarball} | tar xz
~/bin/rvr --version`,
  },
  {
    id: 'cern-lpc',
    label: 'lxplus & LPC',
    badge: 'LCG_109a · EL9 Python 3.13',
    note: 'System `python3` on lxplus and the LPC is 3.9; source an LCG view first for the Python package, or download the Linux binary above.',
    command: `source /cvmfs/sft.cern.ch/lcg/views/LCG_109a/x86_64-el9-gcc13-opt/setup.sh
python3 -m pip install --user "rowver[all]"
~/.local/bin/rvr --version`,
  },
  {
    id: 'proxy',
    label: 'Grid proxy',
    badge: 'Optional · Protected EOS & dCache',
    note: 'Open Data needs no proxy. For protected EOS or dCache areas, put your grid certificate in `~/.globus/` and mint an 8-day proxy — `rvr` bundles IGTF CAs, so no `X509_CERT_DIR` is needed.',
    command: `rvr proxy init
rvr proxy
rvr key new   # optional: Ed25519 key to sign pressed files`,
  },
  {
    id: 'cargo',
    label: 'Cargo',
    badge: 'crates.io · Rust 1.91+',
    note: 'Use the reference `.rvr` reader and writer directly in Rust, or build `rvr` from crates.io.',
    command: `cargo install rvr --locked
cargo add rowver`,
  },
]);

export const CAPABILITIES = Object.freeze([
  {
    num: 'I',
    tag: '12.01 MB saved',
    title: 'Byte-shuffled Zstd & shared offsets',
    body: 'Multi-byte scalars split into byte lanes before Zstd compression, beating tuned Parquet zstd-1 on real NanoAOD. Sibling jagged branches like `Muon_pt` and `Muon_eta` share one offsets array.',
  },
  {
    num: 'II',
    tag: '6.1 ms diff',
    title: 'Per-sample checksums & Ed25519 signing',
    body: 'Every chunk, array, per-sample slice (`by_sample`), buffer, and recipe carries a SHA-256 digest. `rvr diff` tells you which column of which sample changed from headers alone.',
  },
  {
    num: 'III',
    tag: '2 s journal',
    title: 'Resilient pressing over WAN storage',
    body: 'Disk-spooled pressing keeps memory bounded and checkpoints every 2 s for clean resume. Unreachable files become typed holes filled later with `--fill`; door probes separate a down site from lost Wi-Fi.',
  },
  {
    num: 'IV',
    tag: '0 B on disk',
    highlight: true,
    title: 'Derived columns evaluated on read',
    body: 'Store formulas such as `sum(Jet_pt) / nJet` or sample weights under `[derived]` with zero array bytes on disk. Evaluated in parallel via pinned `libm` so macOS and Linux match bit for bit.',
  },
  {
    num: 'V',
    tag: '~61–341 kB',
    highlight: true,
    title: 'Share live studies with `empty` & `refill`',
    body: 'Strip any `.rvr` down to a tiny header shell holding its recipe, lock, checksums, and `<tool>` JSON — small enough for chat or git. Colleagues run `rvr refill` to restore exact bytes from pinned inputs.',
  },
  {
    num: 'VI',
    tag: 'open format',
    title: 'Consumer-agnostic `<tool>` keys',
    body: 'RowVer serves no one application. Scripts, notebooks, and viewers store whatever JSON state they want under their own top-level key, and every `rvr` command preserves it untouched.',
  },
]);

export const CLI_COMMANDS = Object.freeze([
  { cmd: 'rvr new DIR', desc: 'Start a study with CMS Open Data samples & recipe' },
  { cmd: 'rvr samples resolve', desc: 'Pin sizes, Adler-32 & ROOT UUIDs into samples.lock' },
  { cmd: 'rvr branches', desc: 'List TTree branch names and types from the lock' },
  { cmd: 'rvr try "EXPR"', desc: 'Test a recipe expression on the first events' },
  { cmd: 'rvr press', desc: 'Press kept events and columns into one .rvr file' },
  { cmd: 'rvr status', desc: 'Check whether the .rvr is current or has holes' },
  { cmd: 'rvr validate / dump / diff', desc: 'Check SHA-256 & signatures, inspect, or header-diff' },
  { cmd: 'rvr empty / refill', desc: 'Strip to a tiny header shell and restore bit-for-bit' },
  { cmd: 'rvr derive / reproduce', desc: 'Add derived columns or re-press from a .rvr alone' },
]);
