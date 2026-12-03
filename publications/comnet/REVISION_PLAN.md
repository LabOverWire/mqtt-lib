# COMNET-D-26-07322 revision plan

Written 2026-12-01. Status of each step is tracked at the bottom.

## Goal

Resubmit a paper in which every result comes from one build of `mqtt5` and one
loss method, every figure and table shows what the text says about it, and the
text keeps the readability gained so far.

## Why the rework is needed

- The paper uses three builds (evaluation, pacing, 0.51). They are measurably
  different: QUIC against TCP+TLS at 10% loss is 1.81x or 2.02x depending on
  the build, clean-link throughput differs by 14 to 23%, and unpaced
  per-publish delivery by 55 to 59%.
- One headline finding differs between builds. In the evaluation build
  per-topic's tail at 5% loss is above control-only's (164 against 132 ms,
  p = 0.006). In the 0.51 build, on one group, it is not (128.8 against
  120.3 ms, p = 0.15).
- A large share of the Threats section and many in-text restrictions exist only
  because of the builds and the two loss methods.

## Decisions already taken

1. One build for everything: release v0.51.1 (cli 0.29.13), the binary already
   installed on the nine broker, publisher and subscriber VMs.
2. Ask the editor for an extension.
3. Restructuring the text is allowed where it makes the paper better. Numbers
   and claims must stay verified.

## Decisions taken on 2026-12-01

D1 yes (per-packet loss everywhere), D2 yes (rerun the QoS 1 tail, timeout and
EMQX arms), D3 yes (done: commits b81b4822 and c510cb3c), D4 four weeks. The
current due date is Dec 05, 2026; the request asks for Jan 02, 2027.

## Standing authorizations (2026-12-01)

Given so the work can proceed unattended until the paper is ready:

- Start the 12 benchmark VMs once the harness passes its offline checks and a
  smoke test, run the campaign, and stop them at the end.
- Commit at each finished step on `comnet-revision` and push to origin.
- If a headline finding reverses, rewrite the affected text and report the
  list of what held, moved and reversed at the end.
- The extension request was sent on 2026-12-01 as a reply to the reminder.

Still yours: submitting through the editorial system, and publishing the
updated Zenodo deposit.

## Decisions as they were put

| # | Question | My recommendation |
|---|---|---|
| D1 | Loss method for Experiments 2 and 4 | Per-packet loss on the forwarding VM everywhere. Experiment 3 already shows per-buffer loss on the broker inflates QUIC's advantage, so keeping it as the main method in Experiments 2 and 4 keeps the "under this loss method" caveat on every result. Per-buffer stays only as the method comparison in Experiment 3. |
| D2 | Rerun the revision arms that used per-buffer loss (QoS 1 tail, timeout floor, EMQX) | Yes if D1 is yes. About 660 runs. It also lets them run on three groups with QoS 0 controls in the same plan, which removes the "one group" and "no control" caveats. |
| D3 | Commit the current manuscript before the rerun | Yes, as one commit, so the number changes can be diffed against it. |
| D4 | Length of the extension to ask for | Four weeks: one for the testbed, one for analysis, two for the text and letter. |

## Readability rules that must not regress

- One relation per sentence. Split anything that needs rereading.
- Plain words for what happened: "block the line", not "couple the topics".
- No negative straight after "control-only".
- Each results passage follows its figure in reading order, and names the
  panel it describes.
- Each experiment opens with its question, then what we expected, then what we
  found.
- The explanation comes after the result it explains.
- A claim is stated only for the conditions where the figure supports it.
- A point is made in full once and referred to afterwards.
- Every number in the text can be found on a figure or in a table.
- No reference to earlier campaigns or versions of the paper.
- No em dashes.

## Phase 0: extension request

Draft, for you to send through the editorial system or by email. Fill in the
current due date.

> Subject: COMNET-D-26-07322, request for an extension of the revision deadline
>
> Dear Editor,
>
> We are preparing the major revision of manuscript COMNET-D-26-07322,
> "Evaluating Stream Mapping Strategies for MQTT over QUIC", currently due on
> [date].
>
> The reviewers asked for a broader evaluation (QoS 1, payload sizes, a
> comparison with an existing broker). We have run those experiments. They were
> run with a newer release of our implementation than the original results, and
> we found that the two releases differ enough that results from one cannot be
> compared directly with results from the other. Rather than present the two
> sets side by side with caveats, we would like to repeat the original
> experiments with the same release, so that the revised paper rests on a single
> consistent set of measurements.
>
> This requires about one week of testbed time and a full revision of the
> reported numbers. We therefore ask for an extension of four weeks, to [date].
>
> Thank you for considering this request.
>
> Fabricio Bracht

## Phase 1: sizing and harness (no VMs running)

1. Count the runs each experiment needs from the existing plans and scripts and
   produce hours and cost per phase. Rough estimate from the result folders:
   3,500 to 4,500 runs. The revision arms (about 1,830 runs) took about a day
   and a half on three groups, so the rerun is about four to five days of
   testbed time, plus smoke tests and reruns of failed cells.
2. Confirm that the 0.51 benchmark tool can pace publishers. If it can, the
   pacing build disappears. Not verified yet.
3. Port the old experiment scripts to the revision harness
   (`hol_revision_common.sh`, randomized plans, three groups, results guard,
   broker restart before every run).
4. Trim the campaign to what the paper reports. Sweeps and ablations that the
   paper does not cite are not rerun.
5. Move the analysis scripts that still live in session scratchpads into
   `experiments/analysis/`. Add one command that regenerates every figure and
   writes every number the paper quotes into one file.
6. Add the new figure scripts to `generate_all.py`.

### Phase 1 results so far (2026-12-01)

**Pacing.** Verified at tag v0.51.1: the benchmark tool's `--rate` option paces
the publishers in throughput mode. The pacing build is not needed.

**Harness.** `parallel/03e_single_segment.sh` with `03e_plan.py` already runs
throughput and head-of-line cells with per-packet loss on the forwarding VM,
randomized plans, three groups, paced rates, payload sizes and QoS 1. The
rerun therefore adds phases to that runner instead of porting the old scripts.
Missing in the runner today: head-of-line cells at QoS 1, topic-count and rate
sweeps, the timeout floor, the EMQX arms, the single-connection cells of
Experiment 4, connection latency, and the broker delivery window for I1.

**Analysis scripts.** The ad hoc scripts and summaries from the session
scratchpad are copied to `experiments/analysis/revision_adhoc/` (untracked,
not yet cleaned). They are replaced by the single numbers command in step 5.

**Campaign matrix.** Seconds per run are measured from the existing result
folders. Hours are wall time with the three groups running in parallel.

| Step | Cells | Runs | s/run | Hours |
|---|---|---|---|---|
| 2.1 Reference cell | 4 arms x 4 losses x QoS 0 and 1 x 15, broker statistics in every run | 480 | 85 | 3.8 |
| 2.2 Topic and rate sweeps | 4 arms x 8 cells x 2 losses x 12 | 768 | 123 | 8.7 |
| 2.3a Timeout floor | 2 floors x 2 losses x 15 | 60 | 85 | 0.5 |
| 2.3b EMQX | 5 arms x 4 losses x 15, EMQX installed on all three brokers | 300 | 92 | 2.6 |
| 2.4 Throughput loss sweep | 8 configurations x 5 losses x 15 | 600 | 105 | 5.8 |
| 2.5 Paced checks and delivery strategies | as the existing paced and fixed-rate plans | 432 | 70 | 8.5 |
| 2.6 Loss-method comparison | per-buffer and two per-packet placements, TCP+TLS and QUIC | 270 | 105 | 2.7 |
| 2.7 Single-connection limits | stream limit, window, delay and topic sweeps, 10 runs | 480 | 56 | 6.2 |
| 2.8 Connection latency | 3 transports x 5 delays x 15 | 225 | 46 | 1.0 |
| I1 Delivery window | 3 transports x 3 windows x 3 losses x 15, with QoS 0 controls | 540 | 105 | 5.3 |
| I2 Clean-link limits | inside 2.4, plus one profiled run per transport | 3 | 105 | 0.1 |
| Total | | about 4,160 | | about 45 |

- With smoke tests and a quarter of margin for reruns: about 60 hours, two and
  a half days of continuous testbed time.
- Already on the 0.51 build with per-packet loss, and kept: the payload sweep
  (720 runs) and the QoS 1 throughput runs (450 runs).
- Dropped from the rerun because the paper does not report them: the delay
  sweeps of the head-of-line experiment, datagram against stream, resource
  overhead, the build comparison, and the offload ablation. The paper's one
  sentence on the single-connection ablation either goes or is rerun as a
  small arm; decided when Experiment 3's text is rewritten.
- Sweeps use 12 runs per cell (4 per group) where the old plan had 9 to 15.
- Cost: twelve n2-standard-4 VMs for about 60 hours. Not priced yet.

## Phase 2: campaign

Order chosen so that the headline results come first.

| Step | Content | Notes |
|---|---|---|
| 2.0 | Smoke test of every cell type, one run each | Known gotchas: external IPs change on VM start, so the group env files must be rewritten; `rto_min` must not use `lock`. |
| 2.1 | Experiment 2: reference cell at 0, 1, 2 and 5% loss, QoS 0 and QoS 1 in one plan, with broker statistics | Decides whether "control-only is lowest at 5%" survives. |
| 2.2 | Experiment 2: topic sweep and rate sweep at 1% and 5% | Feeds Figure 4 and the rate crossover. |
| 2.3 | Experiment 2: timeout floor and EMQX arms (if D2) | EMQX stays on broker-3 unless installed on the other brokers. |
| 2.4 | Experiment 3: loss sweep, all transports and mappings, QoS 0 | QoS 1 and payload runs already exist on this build. |
| 2.5 | Experiment 3: paced offered-load check and broker delivery-strategy runs | Needs step 1.2. |
| 2.6 | Experiment 3: small per-buffer arm for the loss-method comparison | Replaces the evaluation-build column of Table 3. |
| 2.7 | Experiment 4: stream limit, window and delay sweeps | |
| 2.8 | Experiment 1: connection latency | Smallest; last. |
| 2.9 | Data verification, reruns of failed or contaminated cells, VMs stopped | |

No VM is started without your go-ahead for that step.

### Investigations added to this round

Both come from Table 4, where the numbers are correct but not explained.

**I1. QoS 1 delivers 11 to 14% less than QoS 0 at 1% loss, and nothing less at
5 to 10%.**

- Hypothesis: the broker's delivery window (64 unacknowledged messages per
  subscriber, about 6.25K msg/s at this round trip) still trims the rate at 1%
  loss, where the average is 4 to 5K, and stops mattering once loss holds the
  rate well below it.
- Test: repeat the QoS 1 cells at 0, 1 and 2% loss with the broker's window
  raised to 256 and 1024, next to the default 64, for all three transports, in
  one randomized plan with QoS 0 controls.
- Reading: if the shortfall at 1% shrinks as the window grows, the window
  explains it. If it stays, the cost is in the acknowledgement path, and the
  next step is the broker's in-flight count sampled during the run.
- Harness note: the CLI broker hard-codes 64; the window has to be set through
  a broker config file, which replaces the CLI options.

**I2. On the clean link TCP+TLS delivers 38.0K msg/s against 45.3K for TCP and
46.9K for QUIC.**

- With one build the difference between builds is no longer a question. What
  remains is what limits each transport on the clean link.
- Known from the current data: in the 0.51 build TCP+TLS is 16% below TCP,
  which matches the 15 to 18% of the evaluation build. So the gap between TCP
  and TCP+TLS is stable; the level of all three moved.
- Test: in the clean-link cells of step 2.4, record broker, publisher and
  subscriber CPU per core for every run, and take a CPU profile of the broker
  for one run per transport. Check in every run whether the subscriber host
  saturates, which is what removed 11 of 15 raw TCP runs before.
- Reading: the profile shows whether TLS record encryption, the broker's read
  path or the receiver sets the TCP+TLS rate. The paper then states the limit
  for each transport instead of "limited by receiver and broker together".

## Phase 3: numbers and presentation

1. Regenerate every figure and the numbers file from the new data.
2. Read the new results as a whole before any number goes into the text:
   - For each experiment, state in one or two sentences what the data shows,
     from the figures and per-run spreads, not from the old text.
   - Check the experiments against one another. The reference cell must agree
     with the same cell inside the sweeps, the payload sweep, the timeout arms
     and the EMQX arms; QoS 0 controls must agree across plans; the throughput
     ratios must agree between the loss sweep, the paced runs and the QoS 1
     plan. Any disagreement is investigated and explained, or reported as
     unexplained, before it is written up.
   - Check each mechanism the text offers (packet counts, congestion window,
     stream limit, delivery window, timeout floor) against the new statistics.
   - Write the list of what held, what moved and what reversed, and the story
     the results tell together. The text is then written from that story, not
     by replacing numbers in the old sentences.
3. Tables and figures:
   - Table 4: loss rows only, with QoS 0, QoS 1 and their ratio per transport;
     the clean-link row shown separately and marked as capped by the broker's
     delivery window.
   - Figure 9: full width, or split in two, so the ratio panel is readable.
   - Figures 3, 10 and 11: check against their text the way Figures 5, 6, 8
     and 9 were checked.
   - Table 3: one build, so the build caveat in its discussion goes.
   - Table 2: one implementation row.
4. Text, section by section, in this order: Experiment 2, Experiment 3,
   Experiment 4, Experiment 1, Guidelines, Discussion, Threats, Conclusion,
   Abstract, Highlights.
   - Remove the builds paragraph and every "within one build" restriction.
   - Remove "under this loss method" wherever D1 makes it unnecessary.
   - Rewrite any conclusion whose finding moved.
   - Apply the readability rules to Experiments 1 and 4, which have not had the
     figure-order pass.
5. Full read of the paper for coherence after the last section is done.

## Phase 4: letter, deposit, submission

1. Update the response letter: new numbers, the single build, and a short note
   that the original experiments were repeated and why.
2. Update the Zenodo deposit with the new results and the build checksum.
3. Final checks: every number against the numbers file, every source
   description against the scripts, cross-references, figure and table
   placement, no undefined references, the long line at line 53.
4. Open items carried over: the Saif and Matrawy journal version, the unhedged
   "first measurement" in the letter's opening, whether the MQTT-next
   specification has any formal status at OASIS.
5. Commit when you ask; submit through the editorial system.

## Risks

- A headline finding may reverse. The paper then reports what the new data
  shows, and the guidelines change with it.
- The new build may not reproduce a mechanism the text explains (packet counts,
  window sizes). Those passages are rewritten from the new statistics.
- The extension may be refused. The full rerun goes ahead regardless
  (decided 2026-12-01). If the deadline cannot be met, the paper is prepared
  for another journal; the experiments and the text do not change, only the
  template, the letter and the submission steps.
- The session scratchpad holds analysis scripts and backups. Step 1.5 moves the
  scripts into the repository before anything else depends on them.

## Status

- [x] D1 to D4 decided
- [x] Phase 0: extension requested (sent 2026-12-01, asks for Jan 02, 2027)
- [x] Phase 1: sizing and harness
- [x] Phase 2: campaign (6,314 runs, 14 phases, finished 2026-12-03)
- [x] Investigations I1 and I2
- [x] Phase 3: numbers and presentation
- [ ] Phase 4: letter updated on disk; deposit and submission open
