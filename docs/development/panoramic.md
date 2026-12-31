# Panoramic cases

Panoramic is the test runner for the integration and correctness suites. This page is for people who write or run
cases. [Testing](./testing.md) says what each kind of test is for.

A case is a directory with a `config.yaml` and the files it uses. Panoramic runs the participants the case names,
runs the steps of its procedure against them, and reports what happened. The same file runs on each OS it declares.

## The two suites

The cases live in two directories, one for each purpose. Panoramic runs both the same way, and any step can appear
in either. The directory says what a case is for.

- **`test/integration/cases`** checks ADP on its own. A case starts ADP, usually with the Agent, and checks that it
  starts, stays up, logs what it should, listens on its endpoints, exits as expected, and sends the expected metrics to
  a mock intake. Each case runs on every OS in its `subject_os`: Linux, macOS, Windows, or more than one. See
  [Writing an integration case](#writing-an-integration-case).
- **`test/correctness/cases`** compares ADP with the Datadog Agent. A case sends the same load to both, gives each
  its own mock intake, and ends with a `compare` step. The cases run on Linux. A case where the two sides differ by
  design asserts each side on its own. See [Writing a comparison case](#writing-a-comparison-case).

## What a case is

- **The name.** The directory names the case. The name must be unique among the cases of one run. Panoramic loads
  only the direct subdirectories of a `-d` directory that hold a `config.yaml`.
- **The suite.** The directory above `cases/` names the suite. `test/integration/cases/adp-cmd-host` is in the
  `integration` suite, and `test/correctness/cases/dsd-plain` is in `correctness`. The suite names the case's log
  directory.
- **The subject.** One participant sets `subject: true`. It is the software under test.
- **Participants.** A participant is one piece of software: an image, a pod, or programs on the host. A case names
  each one. A participant name is a lowercase DNS label, because it becomes a container name and a host name.
  `self`, `localhost`, names of only digits and `0x` numbers are errors. The names of endpoints, processes, commands
  and connections start with a lowercase letter and hold lowercase letters, digits and `_`.
- **Participant types.** `type:` names a piece of software that panoramic knows: `agent-adp`, `agent`,
  `datadog-intake`, `millstone` or `millstone-sender`. The type fills in the image, the command, the environment, the
  endpoints and the checks of the software. A participant with no type writes all of that itself.
- **Realization.** A realization is how a participant runs: a Linux container, a Windows container, a pod, or host
  processes. The subject runs in the default of the subject OS: a Linux container on Linux, host processes on macOS,
  and a Windows container on Windows. Every other participant follows the subject. A case sets `realization` only
  when the realization is under test.
- **`subject_os`.** The list of OSes the case runs on: `linux`, `macos` or `windows`. A run selects one. A case that
  does not list it is skipped, with the reason.

The working examples are in `bin/correctness/panoramic/testdata/examples/`. The cases under
`bin/correctness/panoramic/testdata/bad/` show the errors that panoramic finds before it starts anything. Each one
has the substring of its error in `expected.yaml`.

## Running cases

Use the Make targets. They build what a run needs.

```bash
make test-integration          # build the images, run every integration case
make test-integration-quick    # run every integration case, with the images that exist
make list-integration-tests    # list the integration cases
make test-correctness          # run every correctness case
make test-correctness-case CASE=dsd-plain
make test-integration-macos-ci # on macOS: run the cases that declare macOS
```

`panoramic` takes the same options when you run it yourself. Build it with `make build-panoramic` and the courier
with `make build-courier`. The courier is the program panoramic runs inside containers and pods.

```bash
target/release/panoramic run -d test/integration/cases -t adp-cmd-host --no-tui
target/release/panoramic list -d test/integration/cases --json --subject-os linux
target/release/panoramic plan test/integration/cases/adp-cmd-host --subject-os linux
```

| Option | Meaning |
| --- | --- |
| `-d <dir>` | A directory of cases. Repeat it for more than one. |
| `-t <names>` | Run only these cases, as a comma-separated list. A name that matches nothing is an error. |
| `--subject-os <os>` | The OS to run for. It defaults to the OS of the host. |
| `--set <name>=<reference>` | Run `<reference>` where a case names the image or host program `<name>`. |
| `-p <n>` | How many cases run at once. The default is 4. |
| `-f`, `--fail-fast` | Stop after the first failure. |
| `--no-tui` | Print plain text, not the terminal display. |
| `-o json` | Print the run report as JSON. |
| `-l <dir>`, `PANORAMIC_LOG_DIR` | The base directory for logs. The default is the temporary directory. Each run makes a timestamped subdirectory. |
| `-v` | Print the details of every step. |
| `--log-level <level>` | The log level of panoramic and its libraries. The default is `info`. |
| `--kind-cluster-name <name>`, `--kind-node-image <image>`, `--no-delete-kind-cluster` | Set the kind cluster name, select the node image for a new cluster, and control whether to keep the cluster after the run. Without `--kind-node-image`, kind uses its default node image, which is public on Docker Hub. CI passes a copy from the Datadog image mirror. A reused cluster keeps its node image. |
| `--kind-setup-timeout <timeout>` | How long making the kind cluster and loading the images may take before the first case, written like a case `timeout`. The default is `30m`. |

`PANORAMIC_SET` takes the `--set` entries as a comma-separated list. CI uses it to run the cases against the images a
pipeline built. `NAME` is the reference exactly as the case or the participant type writes it. A name given twice is
an error. A name that no case uses is an error too.

On macOS, `--set` also runs the host-process cases against other builds or installs of ADP and the Agent. This example
uses a debug build of ADP and the system-wide Agent in `/opt/datadog-agent`:

```bash
target/release/panoramic run -d test/integration/cases --no-tui \
  --set target/release/agent-data-plane=target/debug/agent-data-plane \
  --set /tmp/saluki-dda/datadog-agent/bin/agent/agent=/opt/datadog-agent/bin/agent/agent
```

`make test-integration-macos-run` sets the two names itself. To give it another Agent, set
`MACOS_TEST_AGENT_INSTALL_DIR`.

`panoramic list` leaves out a case that does not declare the subject OS. With `--json` it prints one entry for each
case with its `suite`, its `runtime` and its `timeout`. The `runtime` is `linux`, `mac` or `windows`, or
`kubernetes_in_docker` for a case that runs pods. The CI generator reads it.

`panoramic plan <case> --subject-os <os>` prints what the case does on that OS as JSON, and starts nothing. `--text`
prints the same for people. It shows each participant's realization, image, command, environment and files, each
endpoint and connection with its address, and the order in which participants start. It plans the case for every OS in
`subject_os`, so a field that fails on any of them is an error on any host.

### Checks before the first case

Before any case starts, one check covers the whole selection. It runs outside the timeout of every case.

1. Each realization that the cases need is available: a Docker daemon for containers, `kind` for pods, and the
   right host OS for host processes. A Windows container needs a Windows host. Host processes need macOS or Linux.
2. Each image is in the daemon. Panoramic pulls an image that is missing, once.
3. Each host program exists and runs. `./x` is a file of the participant, so it is found later. A bare name is
   found on the `PATH`. Any other path is relative to the directory panoramic runs in.
4. The courier exists for each container OS in use.
5. For pods, the kind cluster exists and holds the images. Panoramic makes a missing cluster. The cluster must
   have one node.

A failed check is a harness error that names the case. The run stops with exit code 2 before any case starts.

### Which cases run at once

Cases in containers and pods run in parallel, up to `-p`. Cases with host processes run one at a time, because their
ports are fixed.

### CI

| Job | What it runs |
| --- | --- |
| `test-integration-linux-arm64` | Every integration case on Linux, with the images the pipeline built. |
| `test-integration-linux-amd64` | The same cases on Intel. Pushes to development and merge queue branches skip it. |
| `test-integration-macos-arm64` | The cases that declare macOS, as host processes. |
| `test-integration-macos-amd64` | The same cases on Intel. Pushes to development and merge queue branches skip it. |
| `test-integration-windows-amd64` | The cases that declare Windows, in Windows containers. |
| `generate-correctness-pipeline` | Makes one `test-correctness-<case>` job for each correctness case. |
| `run-correctness-tests` | Runs the generated jobs. A case with pods gets the longer kind template. |

## The case file

```yaml
description: <text>                    # optional
timeout: <duration>                    # required, with a unit: 20m, 180s
disabled: true                         # optional: the case is checked, and no run includes it
subject_os: [linux, macos, windows]    # required, at least one
participants:
  <name>: <participant>                # exactly one has subject: true
procedure:
  - <step>
  - parallel: [<step>, ...]            # assertions only, no nesting
```

A key that its owner does not know is an error before anything starts. The cases under `testdata/bad/` pin such
errors.

### A participant

| Field | Meaning |
| --- | --- |
| `type` | A participant type. Without it, the case writes the participant in full. |
| `subject` | `true` for the software under test. |
| `realization` | `{enclosure, options}`. The enclosures are `linux-container`, `windows-container`, `kubernetes-pod` and `host-process-group`. |
| `connect` | `{<name>: <participant>.<endpoint>}`: the endpoints this participant uses. |
| `with` | Parameters of the participant type. It is an error without `type`. |
| `image`, `command`, `args` | What runs in a container or pod. `command` replaces the entrypoint of the image, and `args` replaces its arguments. |
| `programs` | A list of `{name, path, args, env}`. What runs as host processes. |
| `env` | `{NAME: "text"}`. The environment of every process. Quote each value. |
| `files` | `{<destination or name>: <source>}`. Files placed before the participant starts. |
| `endpoints` | `{<name>: {protocol, port \| path \| name}}`. Where the participant listens. |
| `ready` | `{<endpoint>: <evidence>}`. How panoramic knows an endpoint is ready. |
| `processes` | A list of `{name, exit, output}`: the processes that steps name, and how each is observed. See [Observation](#observation). |
| `commands` | `{<name>: [<program>, <arg>, ...]}`, or `{program, argv, env}`. Command lines that `exec` and the operations run by name. `program` names a program of host processes. |
| `mounts` | A list of `{host, path, read_only}`. Host paths in a Linux container or pod. |
| `collect` | A list of `{path, name, keep}`. Files copied out after the procedure. `keep` is `always` or `on_failure`. |

The case's fields lie over the fields of the participant type. A map merges by key, and an entry of the case replaces
the entry of the type with the same key. Every other field replaces the field below it. A case that sets `command`
and not `args` drops the `args` of the type. The type's own checks run on the result.

A case that sets `image` on host processes, or `programs` in a container, is an error. Two more guards stop a change
that would fail without a message:

- A case that sets `command` or `args`, or replaces a file that a participant type uses to supervise its processes,
  must set `processes` too. Without it, no exit record is written, and a process that never started reads as running.
- A case that makes a connection must not set the environment variable that the connection delivers. The case's value
  would win over the delivered one.

`realization.options` are booleans. A Linux container takes `host_pid` and `host_cgroup_namespace`. A pod takes
`host_pid`, `cri_socket` and `kubelet`. With `kubelet`, the pod runs as a service account that may read the kubelet API
of the kind node, and the node, namespace, service and endpoint metadata of the cluster. This is the access that the
Datadog Helm chart gives a node Agent with no Cluster Agent. A participant type can turn an option on, and a case that
sets the option itself wins.

### Files

A key that looks like a path is a destination. Any other key must be a name that the participant type declares, such
as `datadog.yaml`. A name belongs to some realizations only. `agent-adp` declares `datadog.yaml` in every realization:
`./datadog.yaml` for macOS host processes, and `C:/ProgramData/Datadog/datadog.yaml` for a Windows container. `agent`
declares `datadog.yaml` and `otel-config.yaml` in a Linux container or pod only. In other realizations, write a
destination. Planning checks every OS in `subject_os`, so a name that one of them does not declare is an error even when
the case runs on another.

| Realization | A destination is |
| --- | --- |
| Linux container, pod | An absolute path. |
| Windows container | A path on drive `C:`, written with `/` or `\`. |
| Host process | `./…`, under the directory of the participant, with no `..`. |

A destination that ends in a separator is a directory. The value is a source path, relative to the case directory, or
`{from, template, mode}`. A source stays inside the suite directory. `template: true` marks a UTF-8 file whose
references panoramic fills in. Every other file is copied byte for byte. `mode` is a quoted octal string such as
`"0755"`, and the default is `"0644"`. `mode` is an error on a Windows participant. Two entries that land on one path
are an error, and so is a path that panoramic reserves.

### References

::: v-pre

A reference is a value that panoramic owns, written between double braces. It has one of these forms:

- `{{ self.endpoints.api.port }}`: the `port`, `path` or `name` of an endpoint. `self` is the participant that holds
  the text. In a step, a participant name replaces `self` to name another participant's endpoint. A participant cannot
  do that: it declares `connect` and reads the endpoint through `self.connections`.
- `{{ self.connections.intake.url }}`: the `url`, `host`, `port` or `path` of an endpoint that this participant
  connects to.
- `{{ self.dir }}`: the directory of the participant. `ip`, `container_id` and `pod_uid` read the same way.

A reference is valid in `command`, `args`, `env`, the programs' arguments and environment, a template file, a
readiness pattern and the arguments of a named command. A step takes one only in its template fields. Each `{{`
starts a reference, and there is no escape. Panoramic checks that every reference names something that exists and
that its value is known in time.

### Endpoints and connections

An endpoint has a protocol and one address field.

| Protocol | Address |
| --- | --- |
| `tcp`, `udp`, `http`, `grpc` | `port`. `http` takes `tls: true`. |
| `unix_datagram`, `unix_stream` | `path` |
| `named_pipe` | `name` (Windows only) |

The harness owns each address. A case does not pick a free port: it writes the reference, and panoramic fills in the
value. A participant type already wires its own listeners through its default environment.

`connect: {name: other.endpoint}` makes the endpoint of another participant known to this one. A participant type
names the connections it understands, and each one sets environment for the software. `agent-adp` and `agent` take
`intake` and `dogstatsd_forward`. `millstone` takes `comparison_target` and `baseline_target`. A participant with no
type reads its connections through `{{ self.connections.<name>.url }}`. A connection that nothing uses is an error.

`ready` says when an endpoint is ready: `accepts`, `exists`, `none`, `{http: <path>}` or
`{output: <pattern>, process: <name>}`. A participant that listens on an endpoint starts before the participants that
connect to it.

:::

### Errors that panoramic finds first

`list`, `plan` and `run` load every case and plan it for every OS in `subject_os`. The errors include:

- an unknown key, more or less than one subject, or a participant type that does not support the realization;
- a file source that is missing, or outside the suite directory;
- two files on one path, or a destination that does not fit the realization;
- two endpoints with one address, or a `connect` target that does not exist;
- a reference to something that does not exist, or whose value is not known in time;
- a cycle in the order of creation or start;
- a step that does not decode, or that names a participant, process, command, operation or endpoint that does not
  exist on that OS;
- a step that presumes what no earlier entry of the procedure shows, such as an `intake_from` absence of items that no
  earlier step expects from a sender.

Panoramic cannot check that a program exists in an image, that a script is correct, or that the software opens its
listeners. Those fail at start, in `exec`, or at a readiness timeout, with the output attached.

## Participant types

| Type | Software | Realizations |
| --- | --- | --- |
| `agent-adp` | The Datadog Agent with ADP. | Linux container, pod, macOS host processes, Windows container |
| `agent` | The Datadog Agent alone, as the baseline of a comparison. | Linux container, pod |
| `datadog-intake` | The mock intake. It records what it receives. | Linux container, pod, macOS host process, Windows container |
| `millstone` | The load generator, as a comparison sender and a baseline sender. | Linux container, pod |
| `millstone-sender` | The load generator, as one sender with one target. | Linux container, pod, macOS host process, Windows container |

**`agent-adp` and `agent`.** The default image is `saluki-images/datadog-agent:testing-devel`, and a case writes
another image with `image:`. Both take the default environment from `DEFAULT_ENV` in
`bin/correctness/panoramic/src/participants/datadog_agent.rs`. That environment moves every listener off its default
port. A port that a case binds must be below 49152, because
macOS hands out the ports above it to outbound connections.
Linux containers and pods give outbound connections ports 60000–65535 (`LINUX_SYSCTLS` in
`bin/correctness/panoramic/src/core/backends/mod.rs`).

A case that sets a key of `datadog.yaml` hides the default environment entry of the same setting. The default entry
is withdrawn, and the case must wire the endpoint itself. Panoramic says so when it does not. The same holds when the
case sets `ADP_DD_<NAME>` for `DD_<NAME>`, or another name that the software reads for the setting.

`agent` also sets `DD_DATA_PLANE_ENABLED` to `false`. Without it, the entrypoint of the Agent image turns ADP on, and
ADP serves DogStatsD in place of the Agent.

- *Endpoints of `agent-adp`.* `dogstatsd_udp`, `apm_tcp`, `api`, `agent_otlp_grpc` and `agent_otlp_http` exist by
  default. Opt-in endpoints are `otlp_grpc`, `otlp_http`, `dogstatsd_tcp`, `dogstatsd_uds`, `dogstatsd_uds_stream`
  and `apm_uds` (Linux only), and `dogstatsd_pipe` on Windows. The case turns one on when it writes the reference
  under the key that the software reads.
- *Endpoints of `agent`.* `dogstatsd_udp`, `apm_tcp`, `agent_otlp_grpc`, `agent_otlp_http` and `otel_otlp_grpc`
  exist by default. `otel_otlp_grpc` is for the collector in `otel-config.yaml`, which the case places as a template.
  `dogstatsd_uds`, `dogstatsd_uds_stream` and `apm_uds` are opt in.
- *`with`.* `host_view: true` mounts `/proc` and the cgroup tree of the host, and the Docker socket where there is
  one, and points the software at them. It is not for host processes or Windows. `own_ip: {env: [...], hosts: [...]}`
  sets each variable in `env` to the address of the participant, and maps each name in `hosts` to it. It is for
  `agent-adp` in a container. `trace_agent: false` keeps the trace service of the Agent image from starting in a
  Linux container or pod, so that it doesn't pre-bind the APM port when APM is enabled. It is for `agent-adp`, and
  does nothing on macOS or Windows.
- *Kubelet.* In a pod, both types turn on the realization option `kubelet`. They set `DD_KUBERNETES_KUBELET_HOST` to
  the address of the pod's node, and `DD_KUBELET_TLS_VERIFY` to `false`, because a kind node signs the certificate of
  its kubelet itself. The Agent then gets the pods of the node from the kubelet, and resolves External Data from them.
  A case that does not want this sets `kubelet: false`. A case that sets either setting itself replaces the default.
  There is no Cluster Agent, so the Agent asks the API server for its node's labels and the services of each pod. The
  types also set `DD_KUBERNETES_AD_TAGS_DISABLED` to `kube_service`. The Agent maps pods to their services only every
  minute, so the tag of a participant's Service could appear while a case runs, and split its series at a different
  moment on each side.
- *Files.* `datadog.yaml` is a name that stands for the file the software reads: in every realization of `agent-adp`,
  and in a Linux container or pod of `agent`. `agent` also has `otel-config.yaml`. Other realizations take a
  destination. See [Files](#files).
- *Processes.* `agent-adp` has `adp` and `agent`. `agent` has `agent`.
- *Socket record.* For an `agent-adp` Linux container or pod, the harness keeps `adp-sockets.txt` when the case does
  not pass. ADP listens on fixed ports, and when another socket holds one, ADP fails to start with "Address already in
  use". The record shows what held the port: the network namespace's TCP sockets, the processes that own them, and
  the port range for outbound connections. It is written before ADP first starts and after its first exit, if that
  exit is an error. A case that sets `collect` replaces this entry.
- *Commands.* `agent-adp` names `adp` and `agent`. `agent` names `agent`.
- *Operations.* `agent-adp` offers `config_dump`, `config_set`, `dogstatsd_capture`, `dogstatsd_replay`,
  `dogstatsd_stats`, `workload_tags` and `workload_external_data`. `agent` offers `workload_tags`. See
  [Waiting for a workload](#waiting-for-a-workload).
- *macOS.* ADP and the Agent are two programs. The paths are `target/release/agent-data-plane` and
  `/tmp/saluki-dda/datadog-agent/bin/agent/agent`. `--set` replaces each. `host_view` and `ADP_DD_` keys are errors.
- *Windows.* The image is `saluki-images/agent-data-plane:testing-windows`. It adds no entrypoint of its own.
  Panoramic replaces the base image's entrypoint with one that starts the Agent and then ADP, writes their logs and
  exit records, and restarts nothing. It keeps the container up after both exit, so panoramic can read what they left.

**`datadog-intake`.** It has the endpoints `api` (HTTP) and `dogstatsd_forward` (UDP), and the operation `dump`.
Connect an `agent-adp` or `agent` participant to its `api` endpoint as `intake`. On macOS and Windows, only `agent-adp`
takes `intake`.

- *`with`.* `grpc: true` makes the intake also accept gRPC, on a `grpc` endpoint. Without it the intake has no such
  endpoint, and plans as it always has. The listener knows no service: it accepts a call to any method path, and only
  a protocol that the case names reads the messages of a call. For each call the intake records the method path, the
  headers, with the values of credentials replaced, and, for a method that a protocol handles, the messages, as base64.
  The record is at `/grpc/dump_requests` on the `api` endpoint, and the `dump` operation does not include it. A call to
  a method that no protocol handles is answered at once with `UNIMPLEMENTED`, which says how to name a protocol, and
  the intake logs a warning. Its messages are not read, so it is not left waiting for an answer that only the end of the
  stream would bring. `grpc: {methods: [<name>, ...]}` names the protocols that the intake decodes, which it knows by
  name: see [Adding a gRPC protocol to the intake](#adding-a-grpc-protocol-to-the-intake). A name the intake does not
  know stops it at startup, with the names it does, so the case fails at once. A sender may compress its messages with
  gzip or zstd, and the intake keeps each message once decompressed. No participant type connects to the `grpc`
  endpoint yet.
- *Request records.* The intake keeps a record of each HTTP request that it stores, on the routes
  `/metrics/dump_requests`, `/traces/dump_span_requests`, `/traces/dump_stats_requests`, `/logs/dump`,
  `/events/dump_requests` and `/service_checks/dump_requests`. A record has a `seq` and a `received_at`. One counter
  gives the `seq`, starting at 1, so it is the order of the requests: the records of a route are in `seq` order, and the
  numbers on a route have gaps. A request that the intake does not store gets no number. A trace stats request that the intake rejects with `400`
  gets a number, because the intake stores it before it merges it. `received_at` is the
  intake's own clock, in RFC 3339 UTC with milliseconds. It is for a person who reads a dump: do not compare it with any
  other clock. `?after=<seq>` on each of these routes answers only the records with a greater `seq`. `/requests/latest`
  answers one row for each route and `User-Agent`, with the number of records and the `seq` and `received_at` of the
  latest, without any items. Use it to find out whether the intake got something new.
- *Protocols.* `stateful_metrics` is the `StatefulStream` method of the `datadog.intake.stateful.StatefulIntake`
  service, which Agent Data Plane opens when it sends metrics with the stateful encoding. The intake acknowledges each
  batch with its id, in order, and a batch whose id does not come after the one before it ends the call with
  `INVALID_ARGUMENT`, with a message that says why. It does not read what is in a batch: a decoder does, which the
  protocol makes when a call opens, from the call's headers. `dd-content-encoding` says how the batches are compressed,
  and `dd-state-request-bytes` says how much the stream may define. What a decoder returns is kept where the intake
  keeps the metrics that arrive over HTTP, so `/metrics/dump` shows them like any others, and `/metrics/dump_requests`
  lists each batch that held some as a request to the method path, with a `seq` and a `received_at` like the HTTP
  requests have, so `?after=` and `/requests/latest` see them too. The protocol is registered with a decoder that reads
  nothing, so for now the intake acknowledges a stateful stream and keeps nothing of it, and the batches show only in
  `/grpc/dump_requests`. A decoder has to read what the Foldspace client writes, so it is written where that library
  can be used, which is not here: the Foldspace repository is private, and CI cannot fetch it. The two messages of the
  envelope are copied into `proto/` of the protocol's folder until it is public.

**`millstone`.** It runs two senders in one container with the same seed, so each sends the same payloads. The case
supplies `millstone.yaml` with `template: true`, and its target is a field of the `comparison_target` connection.
Panoramic derives the file of the baseline sender from it. The processes are `comparison` and `baseline`. In a
container, the participant also collects the input capture of the baseline sender.

- *`with`.* `start: on_release` makes both senders wait until a `release` step releases the participant. See
  [Holding a sender until its targets are ready](#holding-a-sender-until-its-targets-are-ready). The default is
  `start: immediately`.
- *Operations.* `release`, with `start: on_release` only.

**`millstone-sender`.** It runs one `millstone` that sends to one target and exits. Use it when a case checks that
traffic reaches the product, and not that two products agree. The case supplies `millstone.yaml` with `template: true`.
The `target` of the file must be one reference to a field of the `target` connection, and panoramic checks it.
The case sets the payload and the `volume` in the file. The participant has one process, `main`, so `exits_with` on
`main` checks that the sender finished. The `millstone` type does not fit such a case: it starts a comparison sender and
a baseline sender, and needs two targets.

**Where the tools run.** `datadog-intake` and `millstone` are the same executables on every OS, and a case names none of
them. Each participant type picks them for the realization:

| Realization | The tools are |
| --- | --- |
| Linux container, pod | `/usr/local/bin/datadog-intake` and `/usr/local/bin/millstone` in `saluki-images/correctness-tools:latest`, which `make build-correctness-tools-image` builds. |
| macOS host process | `target/release/datadog-intake` and `target/release/millstone`, which `make build-correctness-tools-host` builds. Each runs as its own participant. `--set` replaces each path. |
| Windows container | `C:\tools\datadog-intake.exe` and `C:\tools\millstone.exe` in `saluki-images/correctness-tools:testing-windows`, which `ci/tooling/windows-integration-tests.ps1` builds. One image holds both, and each participant runs in its own container. |

### Adding a gRPC protocol to the intake

A protocol is a folder of the intake, `bin/correctness/datadog-intake/src/grpc/<name>/`, and everything that reads its
payloads lives in it. Nothing outside the folder needs to know what the payloads mean.

1. `mod.rs` implements the `Method` trait of the `grpc` module. A method names the protobuf messages that it receives
   and answers with, and returns a call each time it is called. The call gets each request decoded, returns the
   responses to send back, and keeps whatever it must remember of its stream. The decoder that interprets the messages,
   its tests and its fixtures go in the same folder.
2. The message types come from a crate that has them, or from `.proto` files in a `proto/` folder of the protocol.
   Rust does not find `.proto` files by itself: list them in `PROTOS` of the `build.rs` of the intake, which generates
   the Rust types, and include the generated file in a module of the protocol. A crate that CI cannot fetch cannot be a
   dependency, because every job that builds the workspace stops when cargo cannot fetch it. In that case copy the
   definition into `proto/`, and say in its header where it comes from.
3. Declare the folder as a module of `grpc.rs`, and give it a `register` function that adds the method to the state. The
   function is given the intake's `MetricsState`, which is where the HTTP routes keep the metrics they receive, so a
   protocol that writes there is read by a case in the same way. Add `("<name>", <name>::register)` to the table in
   `grpc/protocols.rs`.
4. Name the protocol in a case: `with: {grpc: {methods: [<name>]}}` on the `datadog-intake` participant. Panoramic
   gives the names to the intake in `INTAKE_GRPC_METHODS`.

The intake starts a new call of the method for each gRPC call it gets, so a call keeps its own state. Its tests start a
real gRPC client against the listener: follow the ones in `grpc.rs`. A protocol that reads what its messages hold with a
decoder of its own can test everything around the decoder with a fake one, as `grpc/stateful_metrics/mod.rs` does.

## Steps

A case's `procedure` tells panoramic what to do after the participants start. Each `step` names either an **action**
that changes something or an **assertion** that checks a condition. The other fields are arguments to that step.

For example, `test/integration/cases/dogstatsd-intake-metric/config.yaml` runs a `millstone-sender` participant named
`sender`. It starts once ADP's UDP listener is bound, because it connects to that endpoint. The case then runs these
two steps:

```yaml
- step: exits_with
  on: sender
  process: main
  code: 0
  timeout: 60s
- step: intake_has_metric
  on: intake
  name: integration.intake.counter
  metric_type: rate
  value: 0.6
  tags: [source:integration-test]
  timeout: 120s
```

The sender sends two counts of 3 and exits. ADP exports the total as a rate: 6 counts in 10 seconds, or 0.6 per second.
The assertion polls the `intake` participant's `dump` operation until it finds the matching series or its time runs
out. The gate on ADP's listener shows that ADP bound it. An exit with code 0 shows that the sender submitted its
datagrams, and a UDP send can succeed when the datagram is dropped. The named, tagged rate at the intake is the evidence
of delivery. Neither step needs to know how its participant runs.

Panoramic runs steps in order. A `parallel` block runs assertions together and waits for them all. It cannot contain
actions or another block. If a step does not pass, panoramic leaves later procedure entries `not_run`.

Give time limits a unit such as `30s`. Most steps take their budget from `timeout`, `duration` or `during`.
The [`compare` step](#writing-a-comparison-case) uses the time left in the case. An unmet condition fails a step.
If a step does not report within its budget plus 10 seconds, panoramic marks it `errored`.
If the case timeout stops a running step, panoramic marks it `interrupted`.

To find the available steps, start at `register` in `bin/correctness/panoramic/src/steps/mod.rs`.
Each step's implementation defines its YAML fields, which fields accept [references](#references), and what it needs
from its participants.
When it plans the case, panoramic checks those fields and needs for every OS in `subject_os`. For example, it rejects
the procedure above if `adp` has no `dogstatsd_udp` endpoint or `intake` offers no `dump` operation.

## Observation

Every process of a participant has one exit channel and one output channel.

| Process | Exit | Output |
| --- | --- | --- |
| A host process | The wait result of the child | Its standard output and error |
| The only process of a container or pod | The exit of the container | The container log |
| A supervised process | A record file that a supervisor appends to | A log file that panoramic follows |

An exit has three states: running, exited with a status, or undetermined. Undetermined is an observation error. A
step that needs the status errors, and no code is invented.

A supervisor in a container or pod writes an exit record. Panoramic gives every container and pod two environment
variables, `PANORAMIC_EXIT_DIR` and `PANORAMIC_LOG_DIR`. The format of the record is a contract:

- The record is the file `$PANORAMIC_EXIT_DIR/<name>`, where `<name>` is the `record` of the process.
- The supervisor appends one JSON object for each exit, on its own line: `{"code": 0, "signal": 0, "time":
  "1700000000.25"}`.
- `time` is a Unix time in seconds, with one to nine fractional digits.
- A normal exit has `signal` 0. A death by signal has `code` 256 and the number of the signal.
- A record with code 256 and no signal, or a signal and another code, is an observation error.
- Other fields are ignored, so the format can grow.
- A line counts once its newline is written.
- The first line is final. A restart never returns a process to running.

A container reports a death by signal n as code 128 + n. A record and a host program report 256 and the signal. No
case asserts on a death by signal.

A process writes its output under `<log dir>/<participant>/<process>.log`. A participant with only supervised
processes also has its container log, `_container.log`. A step that names a process searches that process. A
`log_contains` with no process also searches the container log.

A case declares a supervised process in `processes`: `{name, exit: {record: <file>}, output: {file: <file>}}`. Each of
`exit` and `output` can also be `container`, for what the realization reports. A `<file>` is a plain file name. The
case must place the supervisor that writes the files.

## Host processes

A participant with `host-process-group` runs its programs on the machine that runs panoramic.

- The state directory is `/tmp/panoramic`, for every case. Panoramic refuses to start while it exists. The macOS
  job removes it first.
- One case with host processes runs at a time. The ports are fixed, so two such cases would collide.
- A port that a case binds is below 49152. macOS hands out the ports above it as source ports, and refuses to bind
  a port that another process holds.
- A program runs with a cleared environment, plus `PATH`, `HOME` and `TMPDIR` of the runner.
- Panoramic stops a program with SIGTERM to its process group, and SIGKILL after two seconds. A descendant that
  leaves the group, for example with `setsid`, does not get the signal, and it may outlive the case.
- A process has no record and no output file. A host process on Windows is not built.
- A program that dies by signal n has code 256 and the signal.
- Requests go from the runner to the port of the endpoint, so TLS requests work.

## Results

Each run makes a directory `panoramic-<timestamp>` under the log base. The Make targets use
`target/test-output/panoramic/`. Set `SALUKI_TEST_OUTPUT_DIR` to move the shared root, or `PANORAMIC_LOG_DIR` to move
the base for panoramic alone. `make clean-test-logs` deletes it.

| File | Holds |
| --- | --- |
| `run.json` | The whole run: the state, the totals, the selected cases and their reports. |
| `<suite>/<case>/result.json` | One case: its outcome, `assertions` (one entry for each step), `phase_timings`, participants, `reclaim` entries and issues. |
| `<suite>/<case>/result.log` | A short text summary of the case. |
| `<suite>/<case>/plan.json` | The plan of a case that did not pass, as `panoramic plan` prints it. |
| `<suite>/<case>/<participant>/` | The logs of each process, and `collected/` with the files the case collects. |

`run.json` changes during the run, so a passing entry does not show that the run finished. Read the state first. Its
`runtime` key names the subject OS as `linux`, `mac` or `windows`.

```bash
jq '{state, interrupted_reason, running, not_run}' run.json
jq -r '.tests[] | select(.outcome != "passed" or (.issues | length) > 0) | "\(.name) \(.outcome) \(.log_dir)"' run.json
```

Treat an unknown state, outcome or status as a failure. Check `issues` on a pass: they do not change the outcome. The
report types are in `bin/correctness/panoramic/src/machine_output.rs`, and `schema_version` tells the version. The
runner writes `plan.json` from the settled outcome, so a case that does not pass keeps it, even a case that the run
cancelled or dropped after its cleanup grace. A skipped case has no plan. The report lists the file under
`artifacts`.

The exit code of a run is:

| Code | Meaning |
| --- | --- |
| 0 | Every case passed. |
| 1 | A step failed. |
| 2 | A harness error, a case that timed out, or an interrupted run. |
| 3 | Nothing ran: an empty selection, a name that matches nothing, or every case skipped. |

An `errored` step could not be evaluated. Read the `error`, `timeout`, `cause` and step `message` fields first.

**Collected files.** A file that a participant lists in `collect`, or that a step writes, has `keep: always` or
`keep: on_failure`. Panoramic applies the rule to the outcome, and `result.json` lists the files it kept.

**Cleanup.** After every case, panoramic removes what the case made and records each resource as `reclaimed`,
`leaked` or `unsettled`, under `reclaim` in `result.json`. A container case has one `case_scope` entry for its
containers, network and volume. Host processes have `host_process` entries, and the state directory has a `directory`
entry. A pod case has a `namespace` entry and a `node_directory` entry for its directory on the kind node. A pod case with
the realization option `kubelet` also has a `cluster_role` entry for its ClusterRole and ClusterRoleBinding, which are
not in the namespace. The namespace owns them too, so deleting the namespace removes them. A failed
removal adds a `resource_leaked` issue, and an unconfirmed one adds `resource_unsettled`. Neither changes the
outcome.

Send SIGINT or SIGTERM to stop a run with cleanup. A second signal can leave containers behind.

## Writing an integration case

An integration case runs `agent-adp` as the subject, and a `datadog-intake` when it checks what ADP sends. Copy a
case from `test/integration/cases` that uses the same steps.

- When ADP must stay up, end with a `parallel` block of `process_stable_for` and a `log_not_contains` on
  `panicked at|panic: |PANIC` with `regex: true`, so a crash fails the case. When ADP must exit, use `exits_with`.
- Give each step a budget that covers the start of the Agent and ADP. The cases give a readiness step 30 to 60
  seconds, and an `intake_has_metric` 120 seconds to cover a flush.
- Before a `send` to a UDP endpoint, wait for the listener's own startup log with `log_contains`. A probe cannot
  confirm a UDP listener, so `port_listening` is not a readiness gate for it.
- Use `config_key_equals`, `config_set` or an `exec` of the `adp` command for the privileged API of ADP.
  `http_check` and `http_request` cannot reach it.
- To check which intake each kind of telemetry reaches, give each destination its own `datadog-intake` and send one
  fixture for each signal. The `intake` connection sets `DD_DD_URL` and `DD_APM_DD_URL`, and environment masks
  `datadog.yaml`, so a case that sets other intake URLs in `datadog.yaml` does not use it. Give each connection a name
  of your own, such as `main` or `extra`, and refer to its `url` from a template of `datadog.yaml`. See
  [References](#references). Panoramic accepts a connection that a template refers to. `otlp-traces-endpoints` does
  this.
- When several API keys deliver to one intake, `intake_from` takes `api_keys`. It lists every key that may deliver
  selected items, and a request with any other key, or with no key, fails the step. A map gives the exact number of
  items of each key. A list expects at least one item of each key, and suits `trace_stats`, which takes no count. Give
  every step that expects an item the keys of its intake, so that a key that the case does not name cannot deliver. The
  reports, the kept files and the `Debug` form of the step never show the value of a key. The case file, the output of
  `panoramic plan` and the `plan.json` of a failed case do show it, so use only synthetic keys.
- To check that telemetry does not reach an intake, use `intake_from` with `count: 0` and an explicit `settle`. Let
  `settle` cover the time that a wrong delivery needs to arrive. The plan rejects the step unless an earlier entry of
  the procedure has a step that expects the same items from a sender, at any intake. Both steps need the same
  `telemetry` and `select`, so an absence cannot pass because the payload went nowhere, or because of a typo in
  `select`. A step in the same `parallel` entry does not count. An absence with a `sender` in its selector has another
  rule. See [Selecting metrics](#selecting-metrics).
- List only the OSes in `subject_os` where the case passes. On macOS and Windows, write a destination for each file
  that the participant type doesn't name. See [Files](#files).

### Checking a metric at the intake

In the [DogStatsD example](#steps), one metric series must match all the criteria. A series has a name, a set of tags
(including `host:<value>` when present) and a type. On each poll, `intake_has_metric` sums counts and rates across
flushes, merges sketches and takes the latest gauge value. Ask for the total: a partial sum can match an early poll.
`value` uses approximate equality and is not valid for sketches.

When several points of a gauge share its latest timestamp, `intake_has_metric` and `compare` take the largest value,
not the one that arrived last. The Agent and ADP send concurrent requests. Points with the same timestamp can arrive in
either order, so a case can't check which point arrives last. The largest value does not show a change in the other
points, so `compare` also checks that both sides hold the same gauge values at the latest timestamp, in any order. A
known value difference covers a series only when the largest values differ. A difference in the other values alone
always fails `compare`.

With the default `tags_match: subset`, the series can have more tags than the case names. Use `exact` to compare the
full tag sets, without regard to order or duplicates. With `exact`, `tags: []` means no tags and no host. Even an
exact match does not rule out other series. A mismatch message shows the series with that name, or other names it found.

::: v-pre

A tag can hold a [reference](#references), such as `container_id:{{ sender.container_id }}`. The step fills it in when
it runs, so a tag can hold a value that exists only then, such as a container ID. Panoramic checks the reference when
it plans the case. A reference in another field of the step is an error. The report shows the tags with the values in.

:::

### Selecting metrics

The `select` of an `intake_from` step on `metrics` is a selector. Each field that it holds must hold for a series, so a
selector with no field selects every series:

| Field | Selects |
|---|---|
| `name` | The series with this exact name, or with one of the names of a list. |
| `name_prefix` | The series whose name starts with the prefix, or with one of the prefixes of a list. |
| `name_regex` | The series whose name matches the regular expression anywhere. Write `^` and `$` to anchor it. |
| `tags` | The series that hold each of these tags. Other tags are allowed, as with `tags_match: subset`. |
| `sender` | The series of the requests from this sender, and of the requests that have no known `User-Agent`. |
| `not` | The series that the selector in it does not select. With a list of selectors, the series that none of them selects. |

A request with no known `User-Agent` cannot be ruled out, so a selector with `sender` selects its series too. Only the
outer selector takes `sender`. A step whose selector names a sender takes no top-level `sender`.

Write an exception for one name with `name`, not `name_prefix`. As a prefix, `datadog.dogstatsd.client.metrics` also
exempts `datadog.dogstatsd.client.metrics_extra`. The fields of one selector must all hold, so an exception for names
and an exception for prefixes are two selectors in the list of `not`.

An absence with `sender` in its selector checks that this sender sent none of the selected series. Other senders can
send them. The plan rejects it unless an earlier entry of the procedure has a step that expects metrics from that
sender at the same intake, with any `select`. That step shows that the sender delivered to the intake, so the absence
is not empty by accident. When an absence fails, its message lists each selected name once, with the sequence number
of the first request that carried it:

```yaml
# Presence: ADP sent at least one metric to this intake.
- {step: intake_from, on: intake, telemetry: metrics, select: {sender: adp}, timeout: 2m}
# In a later entry of the procedure. Absence: ADP sent no name outside the approved prefixes.
- step: intake_from
  on: intake
  telemetry: metrics
  select: {sender: adp, not: {name_prefix: ["datadog.agent."]}}
  count: 0
  settle: 20s
  timeout: 1m
# Absence: ADP sent no name under `datadog.` outside the approved prefixes, except a name that the fixture sends.
- step: intake_from
  on: intake
  telemetry: metrics
  select:
    sender: adp
    name_prefix: "datadog."
    not:
      - {name_prefix: ["datadog.agent."]}
      - {name: ["datadog.dogstatsd.client.metrics"]}
  count: 0
  settle: 20s
  timeout: 1m
# Count: exactly 3 points of the series that match a pattern and hold a tag.
- step: intake_from
  on: intake
  telemetry: metrics
  select: {sender: adp, name_regex: '^app\.(count|rate)$', tags: ["env:test"]}
  count: 3
  timeout: 2m
```

An absence watches the selected series only. Other series, such as the liveness gauge of ADP, do not restart
`settle`.

The name prefixes under which ADP may send its own telemetry are in
`bin/correctness/panoramic/src/steps/intake/approved.rs`. ADP publishes its own telemetry under `datadog.agent.`. Each
other entry needs a comment that gives the reason that ADP does not send the name under `datadog.agent.`.

### Checking metrics with a value that is not a number

The mock intake keeps a NaN or an infinity as a point value. JSON has no number for these values, so the intake writes
them as the strings `"NaN"`, `"Infinity"` and `"-Infinity"`, and a step reads each string back as its value. The
summary of a sketch is written the same way. A `null` is never a value: it does not decode, and the step errors.

Without `points`, `intake_has_metric` and `intake_from` read finite values only. A non-finite point in any metric of the
dump makes such a step error at once, even if the step selects only finite metrics. So an ordinary case fails on a
non-finite value that it did not expect. A sketch is not a point with a value of its own, so a non-finite summary does
not make a step error.

The Agent sends a non-finite value for some OTLP inputs, and ADP drops it at egress. A case can pin both behaviors if
the steps on the intake of the Agent set `points`, and the steps on the intake of ADP don't. Then a non-finite value in
a dump that a step of ADP reads fails that step. A step passes on the first dump that meets its criterion, so it does
not see a value that ADP sends after that dump.

`intake_has_metric` takes `points: finite`. The step then leaves out the non-finite points of the metrics that have
the name of its criterion before it adds up the metric, and a non-finite point in another metric cannot fail it. It
still fails when the finite points do not meet the criterion, and its message tells how many points it left out. A
metric with only non-finite points does not exist for the step.

`intake_from` takes `points` for metrics. With it, the step counts the points of one class of the selected metrics:

- `finite`: the points whose value is a number.
- `non_finite`: the points whose value is NaN or an infinity.
- `nan`, `positive_infinity` or `negative_infinity`: the points with that one value.

A selected sketch is an error and never a point of a class. Select a series by its full name, so that a sketch of the
same metric stays out of the selection.

A `count: 0` step that has a class needs an earlier step of the same class, or of a class that it holds, that expects
points from a sender, at any intake. An absence of non-finite points then follows a delivery of non-finite points, and
cannot pass because the fixture produced none. A delivery of `nan` points satisfies an absence of `non_finite` points,
but a delivery of `non_finite` points does not satisfy an absence of `nan` points. An absence without `points` counts
every point. A delivery of any class satisfies it.

Without `allow_non_finite`, `compare` also reads finite values only. A non-finite point in any metric of either dump makes the step error, and
the message names the metric and the side. A case whose sides both send non-finite values, and must send the same ones,
sets `allow_non_finite: true`:

```yaml
- step: compare
  telemetry: metrics
  comparison: intake-adp
  baseline: intake-agent
  allow_non_finite: true
  metrics:
    min_series: 4
```

Then NaN matches NaN, and an infinity matches the infinity of the same sign. Neither matches a finite value or the
other non-finite values.

A case that pins a non-finite value that the Agent sends and ADP drops differs by design, so it has no `compare` step. Each side is asserted against the numbers that the fixture produces instead.
`test/correctness/cases/otlp-metrics-nonfinite` is an example. Only the steps on the Agent set `points`. The steps on
ADP don't, except the absences of a series that also has finite points. For a series `app.overflow` that has a point
that overflows to infinity and a finite point of 5e307, these steps pin the Agent's point of positive infinity, the
finite point of the same series on both sides, and the absence of any non-finite point at ADP:

```yaml
- step: intake_from
  on: intake-agent
  telemetry: metrics
  select: {name_prefix: "app.overflow"}
  points: positive_infinity
  sender: agent
  path: /api/v2/series
  count: 1
  timeout: 2m
- step: intake_has_metric
  on: intake-agent
  name: app.overflow
  metric_type: count
  value: 5.0e307
  points: finite
  timeout: 2m
- step: intake_has_metric
  on: intake-adp
  name: app.overflow
  metric_type: count
  value: 5.0e307
  timeout: 2m
# In a later entry of the procedure:
- step: intake_from
  on: intake-adp
  telemetry: metrics
  select: {name_prefix: "app.overflow"}
  points: non_finite
  count: 0
  settle: 15s
  timeout: 2m
```

The absence has `points`, so a non-finite value of another metric does not fail it. To fail the case on a non-finite
value under any name that ADP sends after the dumps of the earlier steps, repeat a step without `points` on ADP in an
entry after the settle, such as the `intake_has_metric` above. It reads the whole dump again and errors on any
non-finite value in it.

### Checking the sketches of a histogram

A histogram that a case sends as a distribution reaches an intake as a sketch, next to its `.count` and `.sum` series.
The series share the name prefix of the sketch, so a step that selects `<name>` with `name_prefix` also selects
`<name>.count`. These classes of `points` on `intake_from` read the sketches only:

- `sketch`: the points that are sketches. A scalar point of a selected item does not count.
- `zero_count_sketch`: the sketches that have a count of zero and at least one bin that holds an observation. The
  Agent sends such a sketch for an OTLP histogram point that reports no observations and has populated buckets.
- `non_finite_sketch`: the sketches whose minimum, maximum, sum or average is NaN or an infinity. The Agent sends such
  a sketch for an OTLP histogram point with a NaN or an infinite minimum, for example. ADP drops it.

A sketch is not a scalar point, so a non-finite summary does not make a step without `points` error. The average of a
zero-count sketch of the Agent is NaN, for example. A scalar class returns an error for a selected sketch.

An absence of sketches follows the same rule as an absence of other points. It needs an earlier step with the same
`select` that expects sketches, or a class of sketches, from a sender, at any intake. A `.count` series of the same name
does not satisfy it, because the series is not a sketch.

`test/correctness/cases/otlp-metrics-zerobins` is an example. The Agent sends a zero-count sketch for each
contradictory point of its fixture, and ADP drops the distribution and keeps the `.count` and `.sum` series. These steps
pin both behaviors for one probe:

```yaml
- step: intake_from
  on: intake-agent
  telemetry: metrics
  select: {name_prefix: "otlpprobe.zerobins.explicit.delta"}
  points: zero_count_sketch
  sender: agent
  path: /api/beta/sketches
  count: 1
  timeout: 2m
# In a later entry of the procedure:
- step: intake_from
  on: intake-adp
  telemetry: metrics
  select: {name_prefix: "otlpprobe.zerobins.explicit.delta"}
  points: sketch
  count: 0
  settle: 15s
  timeout: 2m
```

### Checking the reply to an HTTP request

`http_check` sends a `GET` until the reply has the status it wants. To check the reply to one exact request, use
`http_request`. It sends the request once, and it does not retry, poll or follow a redirect. Wait for the endpoint
with an earlier step, such as `log_contains` or `port_listening`. `http_request` is an action, so it cannot be in a
`parallel` block. It cannot reach a Windows container, because the courier there sends only a `GET`. It cannot reach an
endpoint with `tls: true`, because its client does not trust a test certificate.

`test/integration/cases/otlp-rcv-http` is an example. It sends the same requests to the OTLP/HTTP receivers of ADP and
the Agent. Its request bodies are files in `bodies/`, which `make generate-correctness-fixtures` writes. See
[Static fixtures](./testing.md#static-fixtures).

This example sends an OTLP JSON payload and checks for the reply that the Agent gives. Its `known` entry is
invented for this page, and is not an open ADP gap. It shows how a step records a different reply from ADP, with the
gap and the issue that track the difference:

```yaml
- step: http_request
  on: adp
  endpoint: otlp_http
  request:
    method: POST
    path: /v1/metrics
    headers: {Content-Type: application/json}
    body: {file: bodies/metrics_json.json}
  expect:
    status: 200
    headers: {content-type: application/json}
    body: {text: '{"partialSuccess":{}}'}
  known:
    gap: gap/example-empty-reply
    issue: 1
    reason: >-
      An invented gap: ADP leaves the empty partial success out of its reply, so the body is `{}`. The Agent writes
      `{"partialSuccess":{}}`.
    expect:
      body: {text: '{}'}
  timeout: 10s
```

The `request` holds what the step sends:

- `method` is any HTTP method. `path` starts with `/` and can hold a query. The step sends the path as written, so the
  plan rejects a path that the URL parser would change. Examples are a `.` or `..` segment, a space, a `#`, and a
  character that needs a percent escape. Write the escape in the path yourself.
- `headers` are sent as written. Panoramic compares header names without regard to letter case, and a name given
  twice is an error. The client adds no `Content-Type`, `Content-Encoding` or `Accept-Encoding` of its own. It sets
  `Host`, `Content-Length` and `Accept: */*` itself, so a case cannot name `Host`, `Content-Length` or
  `Transfer-Encoding`. A value cannot start or end with white space, because a peer trims it.
- `body` holds exactly one of `text`, `base64` or `file`. A `file` is relative to the case directory, and panoramic
  reads it when it plans the case. Without `body`, the body is empty.
- `content_encoding: gzip` makes the step gzip the body and send `Content-Encoding: gzip`. A case that sets it cannot
  name `Content-Encoding` in `headers`.

The `expect` holds what the reply must meet:

- `status` is the exact status, from 100 to 599. It is required.
- `headers` gives the exact value of each header it names, or `null` for a header that the reply must not have. The
  values of a repeated header are joined with `, `. A value cannot start or end with white space, because the client
  trims it from the reply. The step ignores the headers that `expect` does not name.
- `body` gives the exact bytes of the body, from `text`, `base64` or `file`. The step compares the body as it
  arrives, and does not decompress it.
- `body_contains` gives bytes that the body contains, from `text` or `base64`. It cannot be empty, because every body
  meets an empty check. A case sets `body` or `body_contains`, not both.

A `known` entry records the reply that ADP gives because of an open gap. It needs `gap`, in the form `gap/<name>`, the
`issue` and a `reason`. Its `expect` replaces some parts of the step's `expect`: the status, a header that `expect`
names, or the body check. The step keeps the other parts. It is an error for the entry to replace nothing, to replace
a part with the same value, or to check a part that `expect` does not check.

- **Known:** the reply meets `expect` with the replacements, and none of the replaced parts of `expect`. The step
  passes, and its message names the gap and the issue.
- **Stale:** the reply meets a replaced part of `expect`. The gap is fixed there, so the step fails. Remove that part
  from the entry, or remove the entry.
- **Unexpected:** the reply meets neither. The step fails, and lists each part of `expect` and of the entry that
  the reply does not meet.

A request that gets no reply in time fails, and a known entry does not cover it. Each message shows the method, the
path, the status, the value of each header that `expect` names, and the first 200 bytes of the body.

### Sending OTLP logs written in the case

`send_otlp_logs` builds one OTLP logs request from the resources and records that the step lists. It sends the request
as protobuf in a `POST` to `/v1/logs` of each endpoint in `to`, once, so every destination gets the same logs:

::: v-pre

```yaml
- step: send_otlp_logs
  to: [adp.otlp_http, agent.agent_otlp_http]
  resources:
    - attributes: {container.id: "{{ load.container_id }}", host.name: my-host}
      records:
        - {body: hello, attributes: {fixture_id: container-id}}
        - {body: warned, severity_text: WARN, severity_number: 13, attributes: {fixture_id: warn}}
  timeout: 30s
```

:::

- `to`: a list of `<participant>.<endpoint>` destinations. Each must be an HTTP endpoint that the runner can reach,
  and the plan checks it. The step cannot reach a Windows container.
- `resources`: each resource has `attributes` and `records`. A record has a `body`, `attributes`, and an optional
  `severity_text` and `severity_number`. Every attribute value is a string. The body, the attribute values, and
  `severity_text` can hold [references](#references); `severity_number` is an integer. The step sets the timestamps of
  each record to the time of the send. The records of a resource share one scope with no name.

The step fails if a destination answers with a status other than 2xx, and shows the start of the body of the reply. It
also fails if a 2xx reply is not a 200 protobuf export response, as OTLP/HTTP requires, or rejects some records in its
partial success.
It does not retry, so wait for each endpoint with an earlier step, such as `port_listening`. Use it for logs that must
hold values that exist only when the case runs. Write other OTLP fixtures in `otlp-fixtures`, as
[Static fixtures](./testing.md#static-fixtures) describes.

### Waiting for a workload

Each side tags telemetry with what it knows of the sender's workload when the telemetry arrives. A case that checks
those tags must wait until each side knows the workload. `workload_has` reads the workload state of a participant
until it holds the entities and External Data entries that the step lists:

::: v-pre

```yaml
- step: workload_has
  on: adp
  entities:
    - id: "container_id://{{ load.container_id }}"
      tags: [service:my-service, kube_container_name:load]
    - id: "kubernetes_pod_uid://{{ load.pod_uid }}"
      tags: [pod_phase:running]
  external_data:
    - {pod_uid: "{{ load.pod_uid }}", container_name: load, container_id: "{{ load.container_id }}"}
  timeout: 3m
```

:::

- `entities`: each entity must exist and hold every tag of `tags`. It can hold more tags. On `agent-adp`, the step
  matches the low-cardinality tags. On `agent`, the tagger list has no cardinality, so the step matches every tag of
  the entity.
- `external_data`: each entry must exist with all three fields. Write `container_id` without its `container_id://`
  prefix. Only `agent-adp` lists External Data, so the plan rejects `external_data` on `agent`.
- The strings of both fields take [references](#references).

The step reads the operations `workload_tags` and `workload_external_data` once a second. They run the debug commands
`agent-data-plane debug workload` and `agent tagger-list` with JSON output. An attempt that fails, such as a command
that errors while the participant starts, counts as unmet. On a timeout, the step lists each unmet entity with the tags
it holds, and each unmet entry with the entries of the same pod UID. If the last attempt failed, it quotes the error.
The step is an assertion, so it can run in a `parallel` block with the same step on another participant.

### Holding a sender until its targets are ready

Panoramic starts all participants before the procedure. A sender can send before the first step. A case whose targets
must know the sender before the first payload, such as a case that checks the origin tags of the sender's
container, holds the sender back with `start: on_release` and releases it once the targets are ready:

::: v-pre

```yaml
participants:
  load:
    type: millstone
    with: {start: on_release}
    files:
      millstone.yaml: {from: millstone.yaml, template: true}
    connect: {comparison_target: adp.dogstatsd_uds, baseline_target: agent.dogstatsd_uds}
procedure:
  - parallel:
      - step: workload_has
        on: adp
        entities:
          - {id: "container_id://{{ load.container_id }}", tags: [kube_container_name:load]}
        timeout: 3m
      - step: workload_has
        on: agent
        entities:
          - {id: "container_id://{{ load.container_id }}", tags: [kube_container_name:load]}
        timeout: 3m
  - {step: release, on: [load], timeout: 30s}
  - {step: log_contains, on: load, process: comparison, pattern: Millstone finished sending, timeout: 5m}
```

:::

The pod and the container of the participant exist from the start, so the targets can learn of them. Only the
sending waits.

`release` takes one participant or a list of them, and releases each in order. For each, it creates the start file
that both senders wait for. A start file that is there already fails the step, because the senders may have sent
already.

If a release fails, the step says which participants it released before it. A sender waits for its start file for at
most 10 minutes.

The plan rejects a participant with `start: on_release` that no `release` step releases, a participant that two
`release` steps release, and a `release` of a participant without `start: on_release`. With `start: on_release`, it
also rejects a case that sets `command`, `args` or `MILLSTONE_START_FILE`, replaces `/etc/millstone/senders.sh`, or
places a file at the start file.

A sender whose `millstone.yaml` sets `aggregation_bucket_width_secs` still waits for the next bucket after the release.
Do not hold back a participant that another participant waits for at start, such as one whose output is the readiness
evidence of another. Participants start before the procedure runs, so that start times out before the release.

## Writing a comparison case

A comparison case runs the Agent and ADP on the same load and compares what each sends to its own intake. Copy
`test/correctness/cases/dsd-plain`.

- One `agent-adp` participant is the subject, and one `agent` participant is the baseline. Both name the image
  with `image:`. A run replaces it with `--set`, and one entry replaces both.
- Each one has its own `datadog-intake`, and connects to it as `intake`.
- `millstone` connects `comparison_target` to the endpoint of ADP, and `baseline_target` to the endpoint of the
  Agent. Both senders send the same payloads.
- Wait for the load to finish first. `log_contains` on `load`, with `process: comparison` and then `process: baseline`,
  waits for `Millstone finished sending`.
- When `compare` reads items that no `intake_from` waits for with an exact `count`, wait until both intakes hold
  everything with `intake_settled`, one step for each intake in one `parallel` block, before `compare`. Name the
  sender of each side and what it sends: `dogstatsd` for a DogStatsD load, `otlp_metrics`, `logs`, `spans`, or
  `traces` when `compare` reads trace stats. Put the case's `intake_from` steps in the same block. The step's module
  doc says how long each one waits and why.
- A sender stays alive once it has sent everything, so the Agent and ADP can still resolve its identity. A case whose
  sides resolve the origin of the load checks the load after the block with `process_stable_for`, as
  `dsd-origin-detection` does. The check fails on an exit at any time since the load started, so a short `duration`
  covers the whole wait.
- A case that tests a setting at its default leaves the setting unset. Check that the default environment of the
  participant type doesn't set it either. The case needs a probe whose output changes when the setting changes, and an
  expectation on that output. Without them, both sides agree whatever the setting does. Run the case once with the
  setting changed on both sides, and check that the expectation fails on each side. `dsd-origin-detection-defaults`
  does this for UDS origin detection and for client origin fields.
- When the fixture has items with known names, wait for each side to deliver them with `intake_from`. Give each step
  an exact `count` when the fixture fixes the number of items.
- End with `compare`, and name the intake of ADP as `comparison` and the intake of the Agent as `baseline`. `compare`
  reads each intake once and does not retry, so run it after the delivery steps, not in the same `parallel` block. A
  case that pins a non-finite value that only the Agent sends has no `compare` step. See
  [Checking metrics with a value that is not a number](#checking-metrics-with-a-value-that-is-not-a-number).

The correctness cases have 8 or 12 minutes to run. A case with pods runs on kind: panoramic creates a missing
cluster, with one node.

### What each side must hold

A comparison answers two questions:

1. Did the fixture's output reach each intake? Two empty intakes can look equal. So can two intakes that hold only
   unrelated telemetry. Set expectations from the fixture, not from what ADP sends today. If the case samples or
   drops telemetry, choose output that should survive.
2. Does ADP's output match the Agent's? For metrics, traces and `logs.records`, `compare` still compares the sides
   when an expectation fails. The failure lists unmet expectations by side first, then differences from the
   comparison. When an intake holds fewer logs than `logs.min_count`, `compare` reports only that count: it does not
   check `logs.records` and does not compare the sides. A [known difference](#known-differences) cannot excuse an
   unmet expectation.

The expectations must also show that each side produced the behavior under test. When neither side applies a
feature, such as a tag that origin detection adds, the sides agree and the comparison passes. So expect the output
that only the feature makes, such as a `series` criterion with the added tag. The case then fails when the Agent
skips the feature too. A count such as `min_series` shows only that the load arrived: use it when the case tests no
feature beyond delivery.

`compare` does not see the encoding or the endpoint of a request. A side that falls back from V3 to V2 sends the same
series and sketches, so `compare` passes it. A case about the encoding must assert the request path with `intake_from`
and `path`, as `otlp-metrics-v3` and `dsd-plain-v3` do.

For logs, set expectations under `logs`:

- `min_count`: the minimum number of records per intake. It is 1 when you leave it out.
- `records`: a list of records that each intake must hold. One record of each side must meet every field of an
  entry, or one record of the side that the entry's `side` names. An entry needs at least one of `select`, `fields`
  or `tags`:
  - `select` and `fields` map a field to the value that it must equal. They match the semantic view of the record:
    the envelope fields, the other top-level keys, and the properties of the content. `select` chooses the records
    that the entry checks. Without `select`, the entry checks every record.
  - `tags` lists tags that the `ddtags` of the record must hold. The record can hold more tags.
  - `side` limits the entry to `baseline` or `comparison`, as for spans (see
    [When only one side meets an expectation](#when-only-one-side-meets-an-expectation)). Pair it with a known
    difference, so that the entries pin the value that each side holds instead of any value at all. To pin both
    values, write one entry for each side. When the other side meets an entry, the step fails.
  - `absent_fields` lists fields of the semantic view, and `absent_tag_keys` lists tag keys, that the record must not
    hold. They apply to every record that meets the rest of the entry, not to one record. A key is the part of a tag
    before the first colon. Don't name an absent field in `select` or `fields`, or an absent key in `tags`.

  Two sides that both add a field or a tag by mistake agree, so the comparison can't show it. Use the absences to check
  that a behavior doesn't add something. One record must still meet the rest of the entry, so an empty side fails.
  `otlp-logs-k8s-origin` uses both.

  When no record meets `select`, `fields` and `tags`, the failure lists up to three records that `select` chooses, and
  the fields and tags that each one holds wrong. When records meet them but hold an absence, the failure lists up to
  three of those records, with the forbidden fields and tags that each one holds. Select a
  record by the values of its identity fields, such as `fixture_id`. Put what the behavior under test adds in `fields`
  and `tags`.

```yaml
logs:
  identity_fields: [fixture_id]
  min_count: 36
  records:
    - {select: {fixture_id: enrich-no-service-tags}, fields: {provider_kind: gke-autopilot}}
    - {select: {fixture_id: enrich-known-key}, tags: ["kube_namespace:enrich-namespace"]}
```

::: v-pre

A string value in `select` or `fields`, at any depth, and an entry of `tags`, can hold a [reference](#references),
such as `container_id:{{ load.container_id }}`. Field names stay literal. `compare` fills in each reference when it
runs, and Panoramic checks it when it plans the case.

:::

A metrics comparison must have a `metrics` section that sets `min_series`, `series` or both, even if the step also
declares a known difference or `absent`:

- `min_series`: the minimum number of series that each side is expected to hold after the filter that removes
  internal telemetry.
- `series`: a list of criteria. One series of each side must meet each criterion. A criterion has a `name`, and
  optionally `tags`, `tags_match`, `metric_type` and `value`. See
  [Checking a metric at the intake](#checking-a-metric-at-the-intake). A criterion without a `name` needs `tags`, and
  a series of any name can meet it. See
  [Check a tag when the names are random](#check-a-tag-when-the-names-are-random). A criterion can also set
  `absent_tag_keys`. See [Check that a tag is absent](#check-that-a-tag-is-absent). A criterion can also set
  `points`. See [Check the exact points of a series](#check-the-exact-points-of-a-series).
- `absent`: series that neither side may hold, by `name` or `name_prefix`. See
  [Check that a side drops a series](#check-that-a-side-drops-a-series).

For traces, set expectations under `traces`:

- `min_traces` and `min_spans`: the minimum numbers of traces and spans that each side is expected to hold.
- `max_traces` and `max_spans`: the maximum numbers of traces and spans that each side is expected to hold. Use them
  when a sampler drops part of the fixture. If both sides keep every trace, the sides still match, but each side fails
  its limit. A limit can't be below the minimum of the same name.
  `test/correctness/cases/otlp-traces-sampling/config.yaml` sets each limit from the count of the side that keeps more.
- `spans`: select spans by `service` and optionally by `name` (the operation name) or `resource`. Each entry needs
  at least one of `name`, `resource` or `meta`. See [Check span tags at each intake](#check-span-tags-at-each-intake).
  An entry can also check the trace chunk that holds each span. See
  [Check the sampling decision of a span](#check-the-sampling-decision-of-a-span).
- `absent`: spans that neither intake may hold. See [Check that both sides drop a span](#check-that-both-sides-drop-a-span).
- `min_stats_groups`: the minimum number of APM stats groups that each side is expected to hold. A group is one
  aggregation key.
- `max_stats_groups`: the maximum number of APM stats groups that each side is expected to hold. Set it to the
  value of `min_stats_groups` to pin the count. A setting that splits or merges groups on both sides then fails the
  step, though the sides match. It can't be below `min_stats_groups`.
- `require_ssi`: whether each side must hold a span with Single Step Instrumentation metadata. It defaults to `true`.
  The Agent and ADP add that metadata to the spans that they send, so the check shows that onboarding ran.

```yaml
- step: compare
  telemetry: traces
  comparison: intake-adp
  baseline: intake-agent
  traces:
    min_traces: 4
    min_spans: 12
    spans:
      - {service: api-gateway, name: opentelemetry.server.request}
      - {service: product-db, resource: SELECT * FROM products}
    min_stats_groups: 3
```

When comparing stats, set `min_stats_groups` if you set span or trace expectations or turn off `require_ssi`.
This minimum counts the groups each intake holds. In spans-only mode (`otlp_direct_analysis_mode: true`), omit
`min_stats_groups`, `max_stats_groups` and `require_ssi`. That mode checks no stats and no Single Step
Instrumentation metadata, so set `min_traces`, `min_spans` or `spans`.

For example, `test/correctness/cases/otlp-traces-stats/config.yaml` requires at least 37 stats groups in each intake.
Its `spans` entries also check that the named probe spans arrived. Neither check proves that a span counted toward
the right group. The [group comparison](#why-one-span-can-produce-two-group-differences) tests that separately.

#### Check a tag when the names are random

Random load has no metric name that a case can write. If both sides leave out a tag, such as a tag that origin
detection adds, they still agree. A `series` criterion without a `name` checks such a tag: a series of any name that
holds every tag of `tags` meets it, after the filter that removes internal telemetry. The `kubernetes.` and
`containerd.` series of the Agent's kubelet and containerd checks do not meet it: they tag the load's container too, and
only this criterion ignores them. The criterion needs at least one tag. If no series of a side meets it, the failure
lists, for each expected tag, the tags with the same key that the other series of the side hold, so that a wrong value
shows.

::: v-pre

A tag of a `series` criterion can hold a [reference](#references), such as `container_id:{{ load.container_id }}`.
`compare` fills it in when it runs, and Panoramic checks it when it plans the case. A reference in a field other than
these tags, the strings of `logs.records` and the values of `traces.spans.meta` is an error.
`dsd-origin-detection-matrix-legacy-high-cardinality` checks the tags of the load's container:

```yaml
- step: compare
  telemetry: metrics
  comparison: intake-adp
  baseline: intake-agent
  metrics:
    series:
      - {tags: [kube_container_name:load, "container_id:{{ load.container_id }}"]}
```

:::

#### Check that a tag is absent

If both sides ignore a setting that removes a tag, they agree. `absent_tag_keys` lists the tag keys that a criterion
forbids. It applies to every series of the side that meets the other fields of the criterion, not to one series. Random
load tags some series without the key, so one series without it shows nothing. One series of the side must still meet
the other fields, so an empty side fails. A key is the part of a tag before the first colon. Write it without a colon,
and don't name it in `tags` too.

`tags`, `metric_type` and `value` also narrow which series must lack the keys. A series without an expected tag can
hold an absent key, and the criterion still passes. To forbid a key on every series of a name, write a criterion with
only `name` and `absent_tag_keys`, and check the other tags in a criterion of their own.

`test/correctness/cases/dsd-tag-filterlist` checks `metric_tag_filterlist`. The filter removes `pod` from
`tagfilter.exclude`, and keeps only `env` on `tagfilter.include`. A series of `tagfilter.miss` keeps `pod`, so the
load reached the side, and its tags reached the filter:

```yaml
- step: compare
  telemetry: metrics
  comparison: intake-adp
  baseline: intake-agent
  metrics:
    series:
      - {name: tagfilter.miss, tags: [pod:pod-a]}
      - {name: tagfilter.exclude, absent_tag_keys: [pod]}
      - {name: tagfilter.exclude, tags: [env:prod]}
      - {name: tagfilter.include, absent_tag_keys: [pod, service, version]}
      - {name: tagfilter.include, tags: [env:prod]}
```

If a side holds a series that meets the rest of a criterion and holds an absent key, the failure lists such series
and their tags with that key. `intake_has_metric` has no `absent_tag_keys`: it passes on the first poll that meets
its criteria, so a series that arrives later could hold the key.

#### Check the exact points of a series

`compare` resolves each series to one value, without its timestamps, so two sides that both drop or shift a timestamp
that a client sets agree. `points` lists the exact raw points that the series must hold. Each point has a `timestamp`,
in seconds since the Unix epoch, and a `value`. A rate point can also set `interval`, in seconds, which needs
`metric_type: rate`. The points of the series must be the listed points, in any order and in any requests. A missing,
extra or duplicate point fails, and so does a wrong timestamp, value or interval. The raw points are not resolved to
one value, so two gauge points with one timestamp both count. `points` can't be combined with `value`.

`test/correctness/cases/dsd-timestamp-extension` sends a count with a sample rate of 0.5, and two gauge samples with one
timestamp, each with a fixed `|T` timestamp. The Agent sends each timestamped sample without aggregation, and ignores
the sample rate of the count. So the count of 20 arrives as one rate of 2 per second over 10 seconds, and both gauge
samples arrive as points. An aggregator keeps one gauge point at a timestamp, so the gauge criterion also shows that the
gauge skipped aggregation:

```yaml
metrics:
  series:
    - name: timestamp.probe.count
      metric_type: rate
      points: [{timestamp: 1656582003, value: 2.0, interval: 10}]
    - name: timestamp.probe.gauge
      metric_type: gauge
      points: [{timestamp: 1656582017, value: 3.0}, {timestamp: 1656582017, value: 7.0}]
```

If the points differ, the failure lists the expected points and up to five points that the series holds.

#### Check that a side drops a series

If both sides ignore a setting that drops a metric, they agree. An `absent` entry names a series that neither side may
hold: `{name: ...}` for one name, or `{name_prefix: ...}` for every name with the prefix. The entry looks at the name
alone, whatever the tags and the type of the series. Like `traces.absent`, it takes no `side`.

A side that holds nothing also holds no absent series. So `absent` alone is not an expectation: set `series` for a
metric of the same load that the setting keeps, so that the load reached the side:

```yaml
metrics:
  series:
    - {name: kept.metric}
  absent:
    - {name: blocked.metric}
    - {name_prefix: dropped.}
```

The check runs after the filter that removes internal telemetry, so a name or a prefix that the filter removes is an
error. If a side holds a matching series, the failure names the side and lists up to three such series.

#### Check span tags at each intake

If ADP and the Agent both leave a password in a URL, their spans can match.
`test/correctness/cases/otlp-traces-obfuscation/config.yaml` checks the scrubbed URL itself, not just whether the
intakes agree:

```yaml
spans:
  - service: probe-obf-url-full-userinfo
    name: client.request
    meta: {http.url: "https://example.com/obf/full?page=2"}
```

The service and operation name select the spans. Each intake must hold at least one, and **every** selected span
must have that `http.url`. One clean span cannot hide a second span with the password. A failure names the intake
and the entry, and shows which tags are missing or have a wrong value.

A string in `meta` means exact equality. A map can set `equals`, `not_contains` or both. For example,
`{not_contains: canary-7f3a}` rejects a tag that contains the fixture's secret. A missing tag fails this check too. To
require that a span has no such tag, write `{absent: true}`; it takes no `equals` and no `not_contains`.

::: v-pre

The strings in `meta` can hold [references](#references). For example, `meta: {container.id: "{{ load.container_id }}"}`
requires the span to have the load's container ID. References also work in `equals` and `not_contains`.

:::

An entry can also check the numeric `metrics` of a span, such as the top-level mark. A number means exact equality, and
`{absent: true}` requires that the span has no such metric. `test/correctness/cases/otlp-traces-toplevel-off/config.yaml`
checks that a `CLIENT` span in the service of its parent has neither mark:

```yaml
spans:
  - service: probe-tlo-a
    name: tlo.client
    metrics: {_top_level: {absent: true}, _dd.measured: {absent: true}}
```

As for `meta`, every span that the entry selects must meet it, and a missing metric fails the check unless it is
`absent`.

#### Check the sampling decision of a span

An intake receives each span in a trace chunk. The chunk has a sampling `priority`, a `dropped_trace` mark and tags. A
sampler that keeps every trace on both sides sends equal spans, so a comparison cannot see it.
`test/correctness/cases/otlp-traces-sampling/config.yaml` checks the decision for each probe span. A `spans` entry can
set these fields of the chunk:

```yaml
spans:
  - service: probe-sampling
    name: otlpprobe.tsamp.002.keep
    priority: 1
    dropped_trace: false
    meta: {_dd.p.dm: "-9"}
    chunk_tags: {_dd.otlp_sr: "0.50"}
```

- `priority`: the sampling priority of the chunk, for example `1` for an automatic keep.
- `dropped_trace`: whether the chunk is marked as dropped. A side still sends a dropped chunk when it holds the spans
  of an analytics event, or when error tracking standalone mode forwards a trace without an error.
- `chunk_tags`: the tags of the chunk, with the same values as `meta`: a string for an exact value, or a map of
  `equals` and `not_contains`. A missing tag fails the entry.

As for `meta`, every span that the entry selects must meet these fields. `side` applies to them too. An `absent` entry
takes none of them.

An entry can also set `env`, the environment that a side sends the span under. The Agent payload that holds the span
must have it: a side fills that env from its own configuration, such as `apm_config.env`, while the env of the tracer
payload comes from the tracer and stays empty for a relayed OTLP payload. Two sides that leave out `apm_config.env`
send the same spans, so only this check shows that a side read the key.
`test/correctness/cases/otlp-traces-obfuscation-features/config.yaml` checks it. An `absent` entry takes no `env`.

#### When only one side meets an expectation

The same case sends a SQL statement with a string that has no end. The Agent writes `Non-parsable SQL query` to the
resource and the `db.statement` tag; ADP writes `SELECT ?`. Here the case requires each side's text on its own intake:

```yaml
spans:
  - side: baseline
    service: probe-obf-sql-unterminated
    resource: "Non-parsable SQL query"
    meta: {db.statement: "Non-parsable SQL query"}
  - side: comparison
    service: probe-obf-sql-unterminated
    resource: "SELECT ?"
    meta: {db.statement: "SELECT ?"}
```

`side` belongs to the expectation. Use `baseline` for the Agent, `comparison` for ADP, or omit it to require both.
It does not excuse a difference between the intakes. A separate [known difference](#known-differences) covers
`span.resource` and `span.meta.db.statement` for the affected service. If ADP starts meeting the expectation too, the step fails and
tells you to remove `side`. Both intakes must then keep sending the scrubbed value.

If both sides leak the same value, there is no difference for a `known_differences` entry to match. For example,
the case records the raw command both send under [issue #3451](https://github.com/DataDog/saluki/issues/3451).
That expectation records the defect, not a successful scrub. When either side fixes it, the expectation must change.

#### Check that both sides drop a span

In `test/correctness/cases/otlp-traces-conversion/config.yaml`, the fixture sends a span with a zero trace ID.
Neither intake should receive it. A valid control span from the same service must reach both intakes:

```yaml
spans:
  - {service: probe-conv-zero, name: Internal, resource: otlpprobe.conv.zero.control}
absent:
  - {service: probe-conv-zero, resource: otlpprobe.conv.zero.trace_id}
```

`absent` selects by `service` and at least one of `name` or `resource`. If either intake has a matching span, the
failure names that side. An `absent` entry takes neither `meta` nor `side`: there should be no span to inspect on
*either* side. Its control must be a `spans` entry for the same service without `side`. Otherwise a fixture that
sends nothing to one intake could look like a successful drop.

### When the intakes hold different sets

Suppose ADP drops a span and changes the resource on another. `compare` reports the missing span by service, name
and resource. It still pairs the remaining spans by span ID and reports the changed resource. It also checks APM
stats when enabled, and reports stale known differences. For metrics, it lists the series on one side only and
compares the values of the series the intakes have in common.

A split trace need not lose any spans. If ADP puts a span in a different trace, the span ID still pairs it with the
Agent's span, but `trace_id` differs. Neither `additional_span_ignore_fields` nor a known difference can hide that
field, even with a wildcard in the known difference path.

## Known differences

A correctness case compares the Agent's intake (`baseline`) with ADP's intake (`comparison`). A **gap** is a
difference between their outputs that we intend to fix. Instead of disabling the case, describe the mismatch in a
`known_differences` entry on its `compare` step. The case can then pass with that difference and still catch others.
Only `logs`, `metrics` and `traces` accept `known_differences`. Metric entries cover the type or the value of a series,
or a series on one side only. Trace entries cover span fields, whole spans or APM stats.

A difference that ADP makes on purpose isn't a gap, and doesn't go in a `known` or `known_differences` entry. Record
it in [Agent differences](./agent-differences.md), and name its entry in the description of the case that pins it.

### Read a known difference

The log comparison tests in `bin/correctness/panoramic/src/steps/analysis/logs/mod.rs` use two logs with the same
message. In `known_differences_pass_and_unknown_ones_fail`, the baseline status is `info` and the comparison status
is `Info`. These are test inputs, not an open ADP gap. Here is how a case could allow the status values to differ:

```yaml
logs:
  known_differences:
    - gap: gap/status-strings
      paths: [envelope.status]
      kinds: [value]
      reason: The two logs use different capitalization for the status.
```

- **Covered:** `info` and `Info` differ at `envelope.status`. This entry allows the difference. The `reason` explains
  it to the reader; it does not restrict the rule to those two strings.
- **Unexpected:** The test logs also differ at `content.attr.k`: one holds `1`, the other `2`. The status entry does
  not cover that path. Unless another entry covers it, the step fails and reports the attribute.
- **Stale:** Suppose both logs have status `info`. The status entry no longer matches a difference, so the step
  fails. Remove the entry when the gap is fixed.

Logs and traces use the same ratchet to enforce this last rule. Without `when`, each path in an
entry must match at least one difference. With `when`, each listed value must match a difference at each path.

A test in `bin/correctness/panoramic/src/steps/analysis/ratchet.rs` shows what happens when two fixtures have a
status gap. The entry covers `envelope.status` with
`when: {fixture_id: [severity-0, severity-1]}`. If ADP fixes `severity-0`, the step reports that path as stale for
`severity-0`, even though `severity-1` still differs. Remove the fixed fixture from `when`; keep the other one.

### Choose what the entry covers

- `gap` names the defect and `reason` explains it. `issue` is its GitHub issue number.
- `paths` names the fields to match. For logs, `content.message` names the message inside the log content;
  `envelope.status` names the status on the envelope. In a dotted path, `*` matches one segment and `**` matches zero
  or more.
- `kinds` limits the kind of difference: `value` (the values differ), `missing` (baseline only) or `extra`
  (comparison only). Logs also support `location` for a field that moved. Without `kinds`, any kind matches.
- `when` limits which records the entry covers. Each named field must match one of its listed values. For logs,
  `when` reads the baseline log's fields. A request header belongs to no log, so a rule with `when` cannot cover it.
  A log or stats entry without `when` applies to every record of that kind.

A metric entry names its series and its difference in fields of its own. See
[When a metric has a different type](#when-a-metric-has-a-different-type).

### When a metric has a different type

The metric comparison tests in `bin/correctness/panoramic/src/steps/analysis/metrics/mod.rs` hold `known.series` as a
count of 30 in the baseline and as a gauge of 3 in the comparison. In
`a_known_type_difference_leaves_the_other_series_compared`, comparing a count to a gauge would not test either value.
These are test inputs, not an open ADP gap. The entry records the type difference under `metrics`:

```yaml
metrics:
  min_series: 1
  known_differences:
    - gap: gap/as-gauge
      issue: 1
      names: [known.series]
      difference: type
      reason: a gauge in the comparison
```

A metric entry has its own fields: `gap`, `issue`, `names`, `difference` and `reason`. It takes no `paths`, `kinds`
or `when`. `issue` is required. `names` lists the series that the entry covers. `difference` is `type`, `value`,
`missing` or `extra`, with the values that each one pins. `compare` rejects an entry that misses a field, or sets a
value that its difference doesn't take.

An entry covers exactly one series of each name that it lists. If it matches a second series of a name, whatever
its tags, `compare` fails and lists the series. So an entry can't hide a series that a regression adds next to the
known one. An entry also goes stale for each name that it no longer matches.

With `difference: type`, each intake must hold the same name and tags with exactly one type. If those types differ,
`compare` leaves that pair out of the value comparison. A missing series or an extra type is not a type difference.

The test also holds `value.series`, a count of 15 on both sides. It must still match, so the entry doesn't hide it.
`compare` doesn't check the values of the pair that it leaves out. A case that needs them uses `intake_has_metric` on
each intake: a count of 30 on one, a gauge of 3 on the other.

### When a metric has a different value

The metric comparison tests in `bin/correctness/panoramic/src/steps/analysis/metrics/mod.rs` hold `value.series` in
both intakes, with the same type and tags. In `a_value_difference_fails_unless_a_known_difference_pins_it`, it's a
count of 15 in the baseline and of 16 in the comparison. These are test inputs, not an open ADP gap. The entry records
the value of each side:

```yaml
metrics:
  known_differences:
    - gap: gap/count-differs
      issue: 2
      names: [value.series]
      difference: {value: {baseline: 15, comparison: 16}}
      reason: the comparison counts one more
```

`compare` leaves the pair out of the value comparison only while the baseline holds 15 and the comparison holds 16.
Copy each value from the failure, which shows `count(15)` and `count(16)`. Set both `baseline` and `comparison`, as
numbers that differ. A value is read as the type of the series, and a rate at its own interval, as `series` reads it in
[What each side must hold](#what-each-side-must-hold). The values must be exactly equal. If either value changes, the entry goes stale, and `compare` reports the pair with its
new values. Update the values if the new difference is still the gap, or remove the entry when the gap is fixed. The
entry pins both values, so the case doesn't need `intake_has_metric` to check the pair that it covers.

An entry can't cover a rate whose interval differs between the intakes, or a sketch that both intakes hold. A sketch
holds more than its count, and a pin on the count would hide a change in its bins, sum, minimum or maximum.

### When only one intake receives a series

Use `missing` when only the baseline holds a series, and `extra` when only the comparison holds it. The other intake
must hold no series with the same name and tags, of any type. Pin the value on the intake that holds the series. In
`a_known_series_on_one_side_only_is_left_out_of_the_comparison`, only the comparison holds `extra.series`, a count of 2:

```yaml
- gap: gap/extra
  issue: 4
  names: [extra.series]
  difference: {extra: {comparison: 2}}
  reason: sent by the comparison only
```

A series that only the baseline holds takes `difference: {missing: {baseline: 2}}`. The failure lists each series on
one side only with its type and value, such as `extra.series (type: count, value: 2)`, or with its count for a sketch,
such as `exp (type: sketch, count: 4)`. The pin of a sketch that only one intake holds is its count. If the value changes, the entry goes stale, and `compare` reports the series.
If both intakes hold the series, the entry goes stale, and `compare` compares the values of the pair. A series with
the same name and tags but another type on the other intake isn't on one side only.

`test/correctness/cases/otlp-metrics-configured-tags-spacing/config.yaml` records a real gap this way. The Agent and
ADP send a gauge and a sketch under different tags, so each series is on one side only. Each series has a `missing`
entry for the baseline and an `extra` entry for the comparison.

### APM stats in an OTLP trace case

The `otlp-traces` fixture sends spans. ADP and the Agent each compute APM stats from those spans and send the stats
to their own intake. For example, a stats group can hold a hit count for a particular service and resource.
`compare` normally checks both outputs. The `otlp-traces-ottl-transform` case uses a collector as its baseline and
sets `otlp_direct_analysis_mode: true`. That option checks spans only, so the step cannot declare a stats gap.

The stats comparison checks every group, not just the first mismatch. Each entry under `traces.known_differences`
needs an `issue`. Choose the path according to what differs:

- `stats.groups`: one intake has a group that the other lacks. Use `when` to identify the group by its fields, for
  example `{service: [api-gateway]}`.
- `stats.<field>`: both intakes have the group, but a field differs. For example, `stats.hits` covers a difference
  in the hit count. A field path also covers differences inside that field, such as a value inside a sketch.

#### Why one span can produce two group differences

The `otlp-traces-stats` fixture gives each behavior it tests a distinct operation name. This makes a group easy to
find in a failure, but the name alone does not identify the group. `compare` pairs groups by their full aggregation
key. For each pair it compares hits, errors, duration and the duration sketches after merging time buckets.

For example, `otlpprobe.tstat.self_parent` names a span whose parent ID is its own span ID. Suppose that the Agent
counts it as a child and ADP counts it as a root. Because `is_trace_root` is part of the key, neither group pairs with
the other. The case then needs two `stats.groups` entries for the same gap:

- `missing`: only the Agent has the group with this name and `is_trace_root: false`.
- `extra`: only ADP has the group with this name and `is_trace_root: true`.

Each entry's `when` names the operation and its root flag. If ADP starts counting the child but still counts the root,
only the `missing` entry goes stale. A separate `span.parent_id` entry covers the field on the span itself.

### A span field or an ignored field?

For a string HTTP status code, the Agent sends both the text and the number. ADP sends only the number.
`test/correctness/cases/otlp-traces/config.yaml` records [this gap][status-issue] on the HTTP spans:

```yaml
- gap: gap/otlp-http-status-code-string
  issue: 3433
  paths: [span.meta.http.status_code]
  kinds: [missing]
  when: {service: [api-gateway]}
  reason: The Agent sends a string HTTP status code in `meta` next to the number. ADP sends the number only.
```

`span.<field>` applies to spans that the two intakes have in common, including in spans-only mode. Use `when` to
select spans by `service`, `name`, `resource` or a combination of these fields. Here, only the missing text on
`api-gateway` spans matches. The numeric status code still has to agree. If ADP starts sending the same text, the
entry goes stale. Putting the field in `additional_span_ignore_fields` instead would skip it on every span, even
after a fix.

If the outputs differ by design, compare what should agree. For example, the Agent and ADP each set a log timestamp
when they encode the log. Panoramic checks that the timestamps are within a minute of each other rather than treating
their difference as a defect.

### When only one intake receives a span

Use `span.<field>` if the spans pair and one field differs. Use `paths: [spans]` only if an open gap explains why
the entire span is on one side. For example, the Agent keeps the second `feat.rare.status` trace in the trace
obfuscation features case, but the rare sampler of ADP drops it. There is no ADP span whose fields `compare` could
check.

The entry for [this gap](https://github.com/DataDog/saluki/issues/3578) sets `kinds: [missing]` and lists the affected
span names in `when`. Use `extra` for a span only ADP sends. A whole-span entry must set `kinds` to `[missing]` or
`[extra]` and select by `name` or `resource`; `service` alone is too broad. Panoramic matches `when` against the span on
the side that has it. If ADP sends the span too, the `missing` path goes stale for that resource and `compare` checks
the paired spans.

[status-issue]: https://github.com/DataDog/saluki/issues/3433
