"""Level 4 production example: completeness checks, bounded-memory f.blocks(),
header tool keys for declarative plot state, and empty/refill sharing.

    python production.py [zmumu.rvr]
"""

# %% Open a pressed file and verify completeness before running an analysis
import os
import shutil
import subprocess
import sys
import tempfile

import matplotlib.pyplot as plt
import numpy as np

import rowver

path = sys.argv[1] if sys.argv[1:] and not sys.argv[1].startswith("-") else "zmumu.rvr"

with rowver.open(path) as f:
    print(f)
    if f.empty:
        raise SystemExit(
            f"{path} is empty (header only). Run `rvr refill {path}` to restore column data."
        )
    if not f.complete:
        print(f"Warning: {path} has {len(f.holes)} hole(s); yields will reflect partial inputs.")
        for hole in f.holes:
            print(f"  {hole['kind']}  {hole['sample']}  {hole['file']}  entries {hole['entries']}")

    samples = f.samples
    labels = f.labels
    # Read per-sample metadata columns for data/MC luminosity normalization
    ev_read = f.sample_columns["events_read"]
    ev_total = f.sample_columns["events_total"]
    data_idx = samples.index("data")
    mc_lumi_scale = ev_read[data_idx] / ev_total[data_idx]

    # %% Stream columns in bounded-memory blocks (at most two blocks live at once)
    bins = np.linspace(60.0, 120.0, 31)
    hists = {s: np.zeros(len(bins) - 1, dtype=np.float64) for s in samples}
    sumw2 = {s: np.zeros(len(bins) - 1, dtype=np.float64) for s in samples}

    for block in f.blocks(["mass", "pt", "weight", "sample"], rows=10_000):
        mass = block["mass"]
        pt = block["pt"]
        w = block["weight"].astype(np.float64)
        s_idx = block["sample"]

        # Apply analysis cuts incrementally on each chunk
        sel = (pt > 10.0) & (mass >= 60.0) & (mass <= 120.0)
        for i, name in enumerate(samples):
            mask = sel & (s_idx == i)
            if not np.any(mask):
                continue
            scale = 1.0 if name == "data" else mc_lumi_scale
            weights = w[mask] * scale
            h, _ = np.histogram(mass[mask], bins=bins, weights=weights)
            h2, _ = np.histogram(mass[mask], bins=bins, weights=weights * weights)
            hists[name] += h
            sumw2[name] += h2

    # %% Inspect yield summary
    centers = 0.5 * (bins[:-1] + bins[1:])
    mc_total = sum(hists[s] for s in samples if s != "data")
    print(f"Data total (60-120 GeV, pair pT > 10): {hists['data'].sum():.0f}")
    print(f"MC expected total: {mc_total.sum():.1f}")

# %% Save reusable plot specification inside a tool key on a working copy
# Using a temporary copy leaves the input zmumu.rvr untouched while showing the
# complete empty -> share -> refill lifecycle.
with tempfile.TemporaryDirectory() as tmp:
    shared_copy = os.path.join(tmp, "shared_zmumu.rvr")
    shutil.copy2(path, shared_copy)

    plot_spec = {
        "observable": "mass",
        "range": [60.0, 120.0],
        "bins": 30,
        "cut": "pt > 10.0",
        "xlabel": "Dimuon mass [GeV]",
        "ylabel": "Events / 2 GeV",
        "mc_stack": [s for s in samples if s != "data"],
    }
    rowver.set_tool(shared_copy, "plot-spec", plot_spec)

    # Empty the working copy (`rvr empty --force --anyway`): header, checksums,
    # study texts, signature, and `plot-spec` remain intact in ~100 kB.
    subprocess.run(["rvr", "empty", shared_copy, "--force", "--anyway"], check=True)

    full_kb = os.path.getsize(path) / 1024.0
    empty_kb = os.path.getsize(shared_copy) / 1024.0
    print(f"Compact header shell for sharing: {empty_kb:.1f} kB (was {full_kb:.1f} kB)")

    with rowver.open(shared_copy) as empty_f:
        spec = empty_f.tools["plot-spec"]
        print(f"Loaded plot-spec from empty file: {spec['observable']} ({spec['cut']})")

    # Render directly using the tool-key specification + streamed histograms
    fig, (ax_top, ax_rat) = plt.subplots(
        2, 1, figsize=(6.5, 5.0), sharex=True, gridspec_kw={"height_ratios": [3, 1]}
    )
    bottom = np.zeros_like(centers)
    for name in spec["mc_stack"]:
        label = labels[samples.index(name)]
        ax_top.bar(centers, hists[name], width=np.diff(bins), bottom=bottom, label=label, alpha=0.85)
        bottom += hists[name]

    data_err = np.sqrt(np.maximum(sumw2["data"], 0.0))
    ax_top.errorbar(centers, hists["data"], yerr=data_err, fmt="ko", markersize=3, label="Data")
    ax_top.set_ylabel(spec["ylabel"])
    ax_top.legend(frameon=False)

    ratio = np.divide(hists["data"], mc_total, out=np.full_like(mc_total, np.nan), where=mc_total > 0)
    ratio_err = np.divide(data_err, mc_total, out=np.zeros_like(mc_total), where=mc_total > 0)
    ax_rat.errorbar(centers, ratio, yerr=ratio_err, fmt="ko", markersize=3)
    ax_rat.axhline(1.0, color="gray", linestyle="--", linewidth=0.8)
    ax_rat.set_ylabel("Data / MC")
    ax_rat.set_xlabel(spec["xlabel"])
    ax_rat.set_ylim(0.5, 1.5)
    fig.tight_layout()
    fig.savefig("production_plot.png", dpi=150)
    plt.close(fig)
    print("Wrote production_plot.png; run `rvr refill <file>` on an emptied copy to restore arrays locally.")
