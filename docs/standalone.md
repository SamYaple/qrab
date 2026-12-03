# Standalone VM without Kubernetes

`contrib/standalone` runs one qrab VM with podman or Docker and no
Kubernetes cluster. The manager supervises QEMU and swtpm, and the VM boots
through UEFI with a persistent TPM 2.0, the demo guest by default.
Redfish, from the manager image too, serves the VM's management API behind
the names and passwords of local accounts.
It is a small subset of qrab;
[What standalone supports](#what-standalone-supports) lists what is left out.

| File | Purpose |
| --- | --- |
| `compose.yaml` | The services, for `podman-compose` or `docker compose` |
| `vm.json` | The VM ([The VM](#the-vm)): the RAM-only demo guest, TCG, UEFI and TPM, with the control socket on |
| `env.example` | Every setting, to copy to `.env` |
| `compose.kvm.yaml` | Optional: KVM acceleration |

## Layout

| Service | Runs | Network | Mounts |
| --- | --- | --- | --- |
| `init` | `chown` of the two volumes to UID/GID 10001, then exits | none | `state`, `control` |
| `accounts` | A copy of the account file into the `accounts` volume, readable by UID 10001 alone, then exits | none | the account file (read-only), `accounts` |
| `manager` | `qrab-manager run --config /etc/qrab/vm.json`: QEMU, swtpm, status and the control socket | none | `vm.json` (read-only), `state` at `/var/lib/qrab`, `control` at `/run/qrab-control`, tmpfs `/run/qrab` and `/tmp` |
| `redfish` | `qrab-redfish --socket /run/qrab-control/manager/control.sock` on `127.0.0.1:8081`, checking passwords against the account file | host | `control`, `accounts` (read-only) |

The manager has no network: the VM has no NIC and the manager opens no TCP
listener. QMP, VNC and the swtpm sockets stay in the manager's private
`/run/qrab`. The manager's control socket, on the `control` volume, is the
only way in ([Managing the VM](#managing-the-vm)).
Redfish sees only the control socket.
Redfish's plain HTTP listeners must bind a loopback address (it refuses to
start otherwise), so it shares the host's network namespace and listens on
the host's `127.0.0.1`.
That namespace is the host's whole network, not only its loopback: a
service in it can reach every address the host can, and every local user
can reach its listeners.
The containers run as UID/GID 10001 with a read-only root filesystem, no
capabilities and `no-new-privileges`, except `init`: it runs as root with
the default capabilities, gives the volumes to that user and exits.
`accounts` runs as root the same way, copies the account file and exits, so
the file on the host needs no particular owner.
`redfish` waits for the manager's control socket, and restarts if it exits.

## Prerequisites

- Linux with podman and `podman-compose`, or Docker with Compose v2.
- For KVM, an openable `/dev/kvm`. Without it the VM runs under TCG.

## The image

The services run the image that `QRAB_MANAGER_IMAGE` names; there is no
default. There are no releases yet, so build it with
`contrib/images/build.sh` and podman, from a checkout of this repository.
The image runs Debian 13's QEMU 10.0, swtpm and OVMF packages, and no
registry is needed:

```sh
export QRAB_REGISTRY=localhost
contrib/images/build.sh manager dev
```

That builds `localhost/qrab/manager:dev`, the image `env.example` names.
Docker Compose needs the image in Docker: `podman save
localhost/qrab/manager:dev | docker load`. The setup is tested with
podman-compose only.

Any other reference your container engine can pull or already holds works
too, such as a release pinned by digest once there are releases:

```sh
QRAB_MANAGER_IMAGE=registry.example.org/qrab/manager@sha256:<digest>
```

## Configuring

Copy the directory, so that your settings and VM configuration live outside
the source tree:

```sh
cp -r contrib/standalone ~/qrab-vm
cd ~/qrab-vm
cp env.example .env
```

Both Compose implementations read `.env` from the project directory, the
one holding `compose.yaml`; run the commands below there. Edit it:

| Variable | Meaning |
| --- | --- |
| `QRAB_MANAGER_IMAGE` | The manager image; required ([The image](#the-image)) |
| `QRAB_ACCOUNTS_FILE` | The account file instead of `./accounts.json` ([Accounts](#accounts)) |
| `QRAB_REDFISH_PORT`, `QRAB_REDFISH_METRICS_PORT` | Redfish's host loopback ports, default 8081 and 9181 |
| `QRAB_REDFISH_PUBLIC_DISCOVERY` | `true` serves the Redfish version object and service root without credentials |
| `QRAB_VM_CONFIG` | Another VM config file instead of `./vm.json` |
| `QRAB_KVM_GROUP` | With `compose.kvm.yaml`, the group that may open `/dev/kvm` |

`compose.yaml` turns these into the services' own settings.
`qrab-redfish --help` lists every setting Redfish reads, one per line, to
add to the `environment` of its service.

### Accounts

The account file names each account, its role and an Argon2id hash of its
password; it never holds a password itself. Admins get every power action;
viewers read status, events and the redacted configuration.
Their event data leaves out the addresses of network clients and
listeners, such as a VNC connection's.
`qrab-redfish account` makes a file with one account from the password on
its standard input, and prints the file. Read the password without echo, so
that it stays out of the shell's history and the process list:

```sh
read -rsp 'Password: ' password; echo
(umask 077; printf '%s\n' "$password" | podman run --rm -i --network none \
    --entrypoint qrab-redfish localhost/qrab/manager:dev account admin admin > accounts.json)
unset password
```

The first `admin` is the account's name (letters, digits, `_`, `-` and `.`,
at most 64), the second its role, `admin` or `viewer`. A file holds up to 16
accounts, each an entry of its `accounts` list:

```json
{
  "accounts": [
    {"username": "admin", "password_hash": "$argon2id$v=19$m=19456,t=2,p=1$...", "role": "admin"},
    {"username": "watcher", "password_hash": "$argon2id$v=19$m=19456,t=2,p=1$...", "role": "viewer"}
  ]
}
```

Redfish reads the file at startup and refuses to start when it is missing,
malformed, or its hashes are not Argon2id with 19 to 32 MiB of memory, two
to four passes and one or two lanes. It checks two passwords at a time and
gives an unknown name the same work as a known one. Each name, known or
not, may have 16 wrong passwords in a burst, then four a second; beyond
that, or when too many checks are waiting, Redfish answers 503 with
`Retry-After`. Changes to the file take effect when `accounts` and `redfish`
run again (`podman-compose up -d --force-recreate accounts redfish`), which
also ends every Redfish session.

### The VM

`vm.json` is the manager's demo VM with `"control_socket": true` and
`"control_dir": "/run/qrab-control/manager"`. Keep `state_dir`,
`runtime_dir` and `control_dir` as they are; they are the mount points. The
manager reads strict JSON and refuses unknown fields:

| Field | Meaning |
| --- | --- |
| `name` | The VM's name, 1 to 63 letters, digits, dots, hyphens or underscores |
| `memory_mib`, `cpus` | Guest memory in MiB and vCPUs |
| `accelerator` | `tcg` (default) or `kvm` |
| `qemu_binary` | The QEMU binary, default Debian's `/usr/bin/qemu-system-x86_64`: QEMU 8.2 or newer, tested with 8.2.2, 10.0.13 and 11.1.3. The manager renders its startup arguments for the release it finds |
| `uefi` | Boot through OVMF: `{}` boots the image's demo disk with the default firmware; `"boot_disk"` names another read-only image, and `"code"` and `"vars_template"` other firmware files |
| `uefi.secure_boot_capable` | `true` declares that `"code"` is a Secure Boot build, such as the image's `/opt/qrab/firmware/OVMF_CODE_4M.secboot.fd`, and turns on SMM and protected flash. Secure Boot itself also needs keys enrolled in the VM's variable store; the default template has none |
| `tpm` | A persistent swtpm TPM 2.0 (`{}`) |
| `disk` | An optional disk: `{"path": "/absolute/file-or-device", "format": "raw" or "qcow2", "read_only": false}`, added to the manager's volumes |
| `startup_timeout_secs`, `shutdown_grace_secs` | How long swtpm and QEMU may take to start (1 to 300 seconds), and how long the guest has to shut down before QEMU is stopped |

For KVM, set `"accelerator": "kvm"` and add `-f compose.kvm.yaml`, which
passes `/dev/kvm` to the manager. `/dev/kvm` is usually `0660 root:kvm`:
rootless podman keeps the caller's groups with the default
`QRAB_KVM_GROUP=keep-groups` (the caller must be in `kvm`); with Docker, set
it to the numeric GID, `getent group kvm | cut -d: -f3`.

## Starting

```sh
podman-compose up -d          # or: docker compose up -d
podman-compose ps
podman-compose logs manager   # the guest's serial console and manager events
```

With KVM:

```sh
podman-compose -f compose.yaml -f compose.kvm.yaml up -d
```

`podman-compose config` (or `docker compose config`) prints the resolved
file, and fails, naming the variable, when `.env` does not set
`QRAB_MANAGER_IMAGE`.
Without the account file, `accounts` exits naming it and Redfish does not
run, so nobody can sign in; the VM still starts.

The manager is healthy while its heartbeat is fresh, including when the VM is
paused or powered off. `ready` additionally requires a running guest:

```sh
podman-compose exec manager qrab-manager ready --config /etc/qrab/vm.json
```

The demo guest prints `QRAB_GUEST_BOOTED`, `QRAB_TPM2_READY` and
`QRAB_GUEST_NO_NIC_OK` on its serial console, in the manager's log.

## Managing the VM

`qrab-manager` in the manager container reads the running manager's state.
`status`, `ready` and `live` read the status file that the manager writes
every second. `inspect`, `control` and `agent` talk to the manager over its
control socket: `inspect` prints one read-only view (`inventory`,
`metrics`, `network`, `boot`, `firmware`, `secure-boot`, the Secure Boot
`settings`, `resources`, `media` or the redacted `config`), and `agent`
asks the guest agent:

```sh
podman-compose exec manager qrab-manager status --config /etc/qrab/vm.json
podman-compose exec manager qrab-manager inspect inventory --socket /run/qrab-control/manager/control.sock
podman-compose exec manager qrab-manager agent ping --config /etc/qrab/vm.json
```

`control` sends one operation, read from stdin as JSON. Power actions are
`{"op": "action", "action": "<action>"}` with `pause`, `resume`, `reset`,
`powerdown`, `nmi`, `reboot` (through the guest agent), `coldrestart`, `on`
or `forceoff`:

```sh
echo '{"op": "action", "action": "powerdown"}' |
    podman-compose exec -T manager qrab-manager control --socket /run/qrab-control/manager/control.sock
```

A powered-off VM stays off inside the running manager until `on`, with the
same TPM and UEFI variables.

## Redfish

Every request, including the service root, needs an account's credentials:
HTTP Basic on each request, or a Redfish session. Without them Redfish
answers 401 with `WWW-Authenticate: Basic`.

```sh
curl -u admin http://127.0.0.1:8081/redfish/v1/Systems/1
```

A session checks the password once: `POST` the name and password to the
session collection, and send its `X-Auth-Token` with each request. `DELETE`
its `Location` to end it; otherwise it ends after 10 minutes without a
request, and a day after it began. An event stream opened with the session
keeps it in use for as long as the stream is open. An account may hold 16
sessions at once, of 64 in all; beyond that, Redfish answers 503 until one
ends.

```sh
read -rsp 'Password: ' password; echo
curl -si -H 'Content-Type: application/json' \
  -d "{\"UserName\":\"admin\",\"Password\":\"$password\"}" \
  http://127.0.0.1:8081/redfish/v1/SessionService/Sessions
unset password
curl -H "X-Auth-Token: $TOKEN" http://127.0.0.1:8081/redfish/v1/Systems/1
```

`Systems/1` reports `PowerState` (`On`, `Paused`, `Off`, ...). Admins reset
the VM with `ComputerSystem.Reset`; `Systems/1/ResetActionInfo` lists the
allowed values (`On`, `ForceOn`, `GracefulShutdown`, `ForceOff`,
`ForceRestart`, `PowerCycle`, `Pause`, `Resume`, `Nmi`, `GracefulRestart`):

```sh
curl -X POST -H "X-Auth-Token: $TOKEN" -H 'Content-Type: application/json' \
  -d '{"ResetType":"ForceOff"}' \
  http://127.0.0.1:8081/redfish/v1/Systems/1/Actions/ComputerSystem.Reset
```

Changes with Basic credentials must be JSON, and Redfish refuses them from
a browser, which would send the credentials by itself.
Redfish also serves the VM's events and their SSE stream, its live metric
report, the guest agent's actions and boot override. An account may keep
four SSE streams open at once, of eight in all.
Its Prometheus metrics, on `127.0.0.1:9181` (`QRAB_REDFISH_METRICS_PORT`),
need no credentials: viewer-level data that every local user can read.
They answer only requests addressed to `localhost` or an IP address, such as
`http://127.0.0.1:9181/metrics`, and 421 to any other host name, so a web
page cannot read them through a name that it points at the host.

Redfish's listeners are plain HTTP on the host's loopback: passwords and
session tokens cross only that loopback, which other local users can
connect to but not read. From another machine, forward the port over SSH
(`ssh -L 8081:127.0.0.1:8081 vm-host`), or put an HTTPS reverse proxy on the
host in front of `127.0.0.1:8081`. Each listener serves 64 connections at
once, and further ones wait. A request's headers must arrive within 10
seconds, and a connection idle for 10 seconds between requests is closed.

## Stopping and state

```sh
podman-compose stop     # shut the VM down; keep the containers
podman-compose down     # also remove the containers; keep the volumes
podman-compose down -v  # also remove the volumes: the VM's TPM and UEFI state
```

Stopping the manager sends SIGTERM: it asks the guest to shut down, waits
`shutdown_grace_secs`, then stops QEMU and swtpm. Compose kills the
container 20 seconds after SIGTERM (`stop_grace_period` in `compose.yaml`),
so keep `shutdown_grace_secs` (at most 120) well below that, or raise both. The `state` volume holds
the persistent UEFI variables, the swtpm TPM and the state lease, so the VM
keeps its TPM identity across `down` and `up`; `down -v` discards it. The
`control` volume holds only the socket. Changing `vm.json` takes effect when
the manager container is recreated (`podman-compose up -d --force-recreate
manager`). Each VM needs its own copy of the directory and a project name of
its own (`podman-compose -p <name>`).
The `accounts` volume holds the copy of the account file, which `accounts`
replaces on every start.
Each VM also needs its own Redfish ports.

## What standalone supports

Supported:

- one VM per Compose project, booted through UEFI from the image's demo boot
  disk (or another read-only `uefi.boot_disk` added to the manager's
  volumes), with a persistent swtpm TPM 2.0 and persistent UEFI variables;
- TCG, or KVM with `compose.kvm.yaml`;
- the manager's power actions, status and guest agent through its control
  socket;
- the native Redfish API with local accounts and their admin and viewer
  roles, by HTTP Basic or Redfish sessions: power, status, events and SSE,
  the live metric report, the guest agent and boot override;
- the manager's probes as health checks.

Not supported:

- guest NICs: the VM has `-nic none`;
- live migration;
- HTTPS on the listeners themselves: they are plain HTTP on loopback, for
  local clients, an SSH tunnel or a reverse proxy you run;
- changing accounts or passwords through Redfish: the account file is
  read-only, and changes to it need the restart that [Accounts](#accounts)
  describes;
- growing CPUs and memory in place: nothing in this setup writes the size
  files that the manager's `hotplug` settings read.

The manager also reads these settings from its environment, which
`compose.yaml` can add to the manager service:

| Variable | Meaning |
| --- | --- |
| `QRAB_MEDIA_ROOT`, `QRAB_MEDIA_MAX_BYTES` | Virtual media: the read-only directory of ISO images the VM may insert, and the largest image (`media` operations) |
| `QRAB_FIRMWARE_ROOT` | The catalog of firmware builds the VM may stage for its next cold boot |
| `QRAB_RESOURCE_SCOPE` | `container` (as `compose.yaml` sets it) reports the whole container's resource usage, not only the manager process |
| `QRAB_IMAGE` | The image reference that the configuration view reports |

## Troubleshooting

- `accounts` exits saying there is no account file: make one as
  [Accounts](#accounts) shows, as `./accounts.json` or the file that
  `QRAB_ACCOUNTS_FILE` names. Docker and podman create a directory in place
  of a missing file; remove it first.
- `redfish` exits with `open Redfish local accounts`,
  `invalid Redfish local account file` or
  `unsupported Redfish Argon2id hash policy`: make the file as
  [Accounts](#accounts) shows.
- Redfish answers 503 with `Retry-After` to a password: that name has had
  too many wrong passwords, or too many password checks are waiting. Wait
  as long as `Retry-After` says, or sign in once and use a session.
- Redfish answers 503 without `Retry-After` to a new session: the account
  already holds 16 sessions. `DELETE` some, or wait 10 minutes for the
  unused ones to end.
- A scrape of the Prometheus metrics gets 421: it addressed the host by
  another name than `localhost`; scrape `127.0.0.1` or `localhost`.
- `Address already in use`: another process holds a port on the host's
  loopback; change `QRAB_REDFISH_PORT` or `QRAB_REDFISH_METRICS_PORT`.
- The manager cannot open `/dev/kvm`: see [The VM](#the-vm) for the group,
  or set `"accelerator": "tcg"`.
