# Evaluating Stream Mapping Strategies for MQTT over QUIC

Manuscript for Computer Networks (Elsevier), with the scripts that measured, analysed and plotted its results.

The paper defines three ways of mapping MQTT traffic onto QUIC streams (control-only, per-topic and per-publish) and measures them against TCP and TCP+TLS on one broker implementation, `mqtt5`.

## Layout

```
comnet/
├── submission/              Manuscript source
│   ├── main.tex             Manuscript in one file; Figures 1 and 2 are drawn in it with TikZ
│   ├── references.bib       Bibliography
│   ├── main.bbl             Compiled bibliography
│   ├── main.pdf             Built PDF
│   ├── Figure_3.pdf ... Figure_12.pdf   Data figures
│   ├── biography.docx       Author biography
│   └── cas-dc.cls, cas-common.sty, cas-model2-names.bst   Elsevier CAS class and styles
│
└── experiments/
    ├── parallel/            Measurement scripts, run from a workstation against the VMs
    ├── netem/               Delay and loss on the forwarding VM and on the broker
    ├── monitor/             Resource, TCP and router sampling during a run
    ├── setup/               VM setup: certificates, kernel pinning, EMQX
    ├── terraform/           VM definitions
    ├── bench/               Patch that adds publish jitter to the benchmark client
    ├── analysis/            Numbers, statistical tests and figures
    ├── tests/               Tests of the analysis code and of the measurement plans
    └── results-revision/    Measurement data (not in git, see "Data")
```

The sections below name the files that the paper's results depend on. Files in `experiments/` that they do not name are not used by the paper.

## Experiments

| # | Experiment | Measures | Figures and tables |
|---|---|---|---|
| 1 | Connection establishment latency | Time from opening a connection to the MQTT CONNACK over TCP, TCP+TLS 1.3 and QUIC, at one-way delays of 0 to 200 ms | Figure 3 |
| 2 | Head-of-line blocking | Per-topic latency and the number of topics delayed together under packet loss, against topic count, publish rate, QoS, payload size, publish timing, TCP's minimum retransmission timeout, and with EMQX as the broker | Figures 4 to 9, Table 3 |
| 3 | Throughput under loss | Delivered message rate at 0 to 10 % loss, under four ways of applying the loss, at QoS 0 and QoS 1, and at fixed publish rates | Figure 10, Tables 4 to 6 |
| 4 | What limits a single connection | Publish rate of one connection against the concurrent stream limit, the stream receive window, topic count and delay | Figures 11 and 12 |

## Testbed

| Parameter | Value |
|---|---|
| Hardware | GCP n2-standard-4 (4 vCPU, 16 GB RAM), zone us-west1-b |
| Topology | Three identical groups, each with a broker, a publisher, a subscriber and a forwarding VM |
| OS | Ubuntu 24.04 LTS, kernel 6.17.0-1008-gcp |
| Implementation | `mqtt5` 0.51.1 (`mqttv5` CLI 0.29.13) as broker and benchmark client |
| QUIC library | Quinn 0.11 |
| TLS | rustls 0.23, TLS 1.3 |
| Congestion control | CUBIC for QUIC and TCP |
| Network emulation | `tc-netem` on the forwarding VM, on packets from the broker to the clients; Experiment 3 also applies it on the broker |
| Reference broker | EMQX Enterprise 5.10.5 in the EMQX comparison of Experiment 2 |

The manuscript's Table 2 gives the complete list of parameters.

## Data

The measurement data is archived on Zenodo: [10.5281/zenodo.19098819](https://doi.org/10.5281/zenodo.19098819). Extract it so that `experiments/results-revision/` exists. Its `README.md` describes the directory layout, the files of one run, the columns of `manifest.csv` and the software versions.

The data has one directory per phase and VM group, named `<id>_<phase>_g<group>`. A phase is one measurement plan. The same plan ran on each group, in an order randomized separately for each.

## Reproducing the numbers and figures

The analysis needs Python 3 with `numpy`, `scipy` and `matplotlib`. Run from `experiments/`.

```bash
python3 analysis/rerun_numbers.py --results results-revision --out <dir> --jobs 6
```

writes `numbers.json` and `numbers.md` to `<dir>`: every case of every phase with its per-run values, its summary, the pairwise tests and the derived ratios.

```bash
python3 analysis/figures/generate_all.py --results results-revision --out <dir> --jobs 6
```

writes each figure as PDF and PNG, plus a copy `Figure_<n>.pdf` named after its number in the paper. It reads the packet captures, so it takes about 20 minutes.

```bash
python3 analysis/rerun_consistency.py --results results-revision --jobs 6
```

compares cases that were measured in more than one phase.

```bash
python3 -m pytest tests -q
```

runs the tests of the analysis code.

### Figures

| Figure | Module in `analysis/figures/` | Phases |
|---|---|---|
| 3 | `fig08_connection_latency.py` | `connlat` |
| 4 | `fig_hol_excess.py` | `holref`, `holsweep`; `holpackets`, `sweeppackets` for the dashed line |
| 5 | `fig_hol_qos1.py` | `holref` |
| 6 | `fig_payload_sweep.py` | `holpayload` |
| 7 | `fig_hol_jitter.py` | `holjitter` |
| 8 | `fig_tcp_rto.py` | `holrto`, `holref` |
| 9 | `fig_emqx_mapping.py` | `holemqx` |
| 10 | `fig09_throughput_vs_loss.py` | `tput`, `tputmethod` |
| 11 | `fig_transport_limits.py` (`limit_sweep`) | `limits` |
| 12 | `fig_transport_limits.py` (`model_collapse`) | `limits` |

`generate_all.py` runs all of them. `rerun_data.py` loads the phases, and `style.py` and `strip_panels.py` hold the shared colours, labels and panel layout. The flow-control bounds of Figures 11 and 12 come from `analysis/limits_model.py`.

### Tables

| Table | Phases |
|---|---|
| 3 | `holsweep`, with the reference case from `holref` |
| 4 | `tput` (loss on the forwarding VM), `tputmethod` (the three other ways of applying it) |
| 5 | `qos1` (upper block), `tputwindow` (lower block) |
| 6 | `cleanrate` |

### Packet-level analyses

These modules read the packet captures and the per-message traces. Each takes `--results results-revision`.

| Module in `analysis/` | Result in the paper |
|---|---|
| `lost_packets.py` | Topics carried by each lost packet against the topics that were delayed (Experiment 2) |
| `loss_groups.py` | Share of loss bursts that delayed one topic with per-publish streams |
| `send_holds.py` | Bursts that the broker held while the congestion window was full; `--hold-ms 15` gives the shares with the 15 ms criterion (Threats to Validity) |
| `loss_repairs.py` | The two ways a loss is repaired at 125 msg/s with control-only delivery (Experiment 2, rate sweep) |
| `hold_wait.py` | Split of the mean latency into hold and wait under publish jitter (Figure 7) |
| `tail_hold.py` | Hold of the slowest 1% of each topic's messages in the two brokers (Experiment 2, comparison with EMQX) |
| `round_pacing.py` | Packet groups of each publish round in the `holgrid` captures and late messages of `holpayload` on the clean link (Experiment 2, payload size) |
| `spike_threshold.py` | Co-delayed topics with a lower spike threshold (Threats to Validity) |

## Running the measurements

The scripts in `experiments/parallel/` run on a workstation with `gcloud`, `ssh` and bash 4 or newer, and drive the VMs of one group. They read the addresses of that group from `parallel/group<n>.env` (`BROKER_IP`, `BROKER_SSH_IP`, `PUB_IP`, `SUB_IP`, `PUB_INTERNAL_IP`, `SUB_INTERNAL_IP`, `ROUTER_IP`, `ROUTER_HOP_US`, `SSH_USER`) and the GCP project and account from `GCP_PROJECT` and `GCP_ACCOUNT`.

1. **VMs.** `terraform/` and `setup/provision.sh` define the broker and client VMs. `setup/pin_kernel.sh <release>` pins the kernel, `setup/generate_bench_certs.sh <broker ip>` creates the TLS and QUIC certificates, and `setup/install_emqx.sh` installs EMQX on a broker VM for the EMQX comparison.
2. **Forwarding VM.** `GROUP=<n> bash parallel/03e_infra.sh up` creates the forwarding VM of a group and routes the traffic between the broker and its clients through it. `guest` copies the `netem/` and `monitor/` scripts to it and configures its forwarding, `tools` installs `bpftrace` on it and on the broker, `health` and `smoke` check that the broker's traffic crosses it without loss, and `hop` measures the delay that the extra hop adds, which goes into `ROUTER_HOP_US`.
3. **Binary.** `GROUP=<n> bash parallel/03f_binary.sh install <binary> <name>` copies a build of `mqttv5` to the broker, publisher and subscriber, and `use <name> <sha256>` selects it after checking its checksum on all three.
4. **Runs.**

   ```bash
   export GCP_PROJECT=<project> GCP_ACCOUNT=<account>
   export REVISION_BUILD_SHA=<sha256 of the mqttv5 binary>
   bash parallel/run_rerun_campaign.sh <group> <phase> [<phase> ...]
   ```

   runs the phases one after another on one group and repeats a phase that did not complete. Each phase is one call of `parallel/03e_single_segment.sh` with `GROUP` and `PHASE` set. That script writes the randomized plan with `parallel/03e_plan.py`, records the software versions and checksums of every host, and then, for each run, sets the delay and loss, starts the broker and the monitors, runs `mqttv5 bench`, collects the result files and appends one row to `manifest.csv`. A later start skips the runs that are already in the manifest.

The `holjitter` phase needs a second client binary, `mqttv5-publish-jitter`, built with `bench/publish_jitter.patch` applied, and its checksum in `JITTER_CLIENT_SHA`.

`DRY_RUN=1` makes `03e_single_segment.sh` print the runs of a phase and an estimate of its duration without executing anything.

## Building the manuscript

```bash
cd submission
pdflatex main && bibtex main && pdflatex main && pdflatex main
```
