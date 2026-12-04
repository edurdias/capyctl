# CapyCTL 0.2.2

CapyCTL 0.2.2 is a patch release for the 0.2 line, with fixes for GPU
readings at startup, normal-stop state closure, file creation permissions
and installer compatibility checks.
Upgrade is a binary replacement. The store schema and migration sequence
(stamp 66) are unchanged from 0.2.0 and 0.2.1: 0.2.2 adds no migration,
so a store opened or created by 0.2.2 can be opened by 0.2.1 and 0.2.0 again.
Wire protocol definitions, lock paths and lock formats are unchanged too.
Do not open that state with a development build from `main`: a later minor
release may migrate it beyond what any 0.2.x binary can read.

## Remarks for people upgrading

- **A missing GPU reading no longer changes the stored memory shape.**
  A standalone role whose stored generated policy requires a GPU, or a host
  whose document declares one, now refuses startup with `device_unobserved`
  (exit 4) if the GPU cannot be observed. A failing `nvidia-smi` is retried
  every second within a 30-second retry window; with a final bounded attempt,
  the total can be about 40 seconds. This is a timeout bound, not a measured
  boot time. A missing or unrunnable tool is refused without that wait.
  The stored policy and deployments are not re-sized against host RAM.
  Packaged services restart the role after 5 seconds and keep retrying.
  A machine whose stored state requires no GPU still starts as before, with
  a warning for a failed or unrunnable tool; an absent tool remains silent.
  Restart it once the GPU answers. `capyctl init host` also refuses to write
  a policy when an installed GPU tool gives no usable answer.
- **Removing the last card is not an automatic migration.**
  `No devices were found` is not proof that a card was removed rather than
  temporarily unavailable. Before removing it, stop the engines while the
  role can still run, stop the role, and start with a new, empty state
  directory. Keep the old state as a backup, not as the new GPU-less role's
  state. For an enrolled host, drain it before removal and enrol the changed
  machine with a new host name; removing device domains from its document
  under the old name is refused. A valid reading that confirms another
  supported memory shape still permits the existing generated-policy migration.
  See [GPU readings at startup](../operations/install.md#a-card-that-is-not-ready-at-boot).
- **The installer checks the binary's C library requirements.**
  The x86_64 binary strictly needs glibc 2.34; glibc 2.34–2.38 can run it
  but the loader warns about a weak `GLIBC_2.39` requirement on each start.
  The aarch64 binary needs glibc 2.39 outright. glibc 2.39 or newer avoids
  both cases. The installer reads the built binary's requirements from
  `BUILDINFO` after verifying the archive, before placing files: it refuses
  an older glibc or musl, warns below the weak requirement, and warns but
  continues if it cannot determine the C library.
  This check works with 0.2.2 archives onward; 0.2.1 and earlier archives
  lack those fields and are not checked against a guessed requirement.
  No static or older-glibc build is offered. See
  [binary compatibility](../operations/install.md#the-c-library-the-binary-needs).
- **Server and host state closes on a normal stop.**
  Ownership is held until the connections close. After a normal server stop,
  `capyctl preflight --role server` can give a definite answer in a supported
  environment, rather than returning 28 just because the server left its
  write-ahead log nonempty. A server stopped by 0.2.1 or earlier can still
  return `preflight_unavailable` (exit 28) until its next normal start
  recovers that log; a subsequent normal stop with 0.2.2 closes it.
  Do not delete or truncate the log. A refused start also closes state it
  opened. Engines still keep running across a role stop. Other preflight
  limits remain: restricted kernel views, unsupported filesystems and
  recovery requiring a writable open can still produce 28. See
  [preflight guidance](../operations/install.md#non-writing-state-preflight-for-a-supervisor).
- **New private files do not depend on the shell's umask.**
  New private state and model-source control directories use 0700, and new
  database and model-source control files use 0600. Downloaded content,
  including new downloads into an existing store, requests 0755 directories
  and 0644 files, subject to the operator's umask and default ACLs: readable
  where permitted, never group- or other-writable. Existing model-source
  files and directories are unchanged; existing store and secret-key leaf
  permission repairs remain. Restrict the models directory for private
  downloads. Installer support files retain their intended public modes
  even under a restrictive caller umask.
- **TensorRT-LLM is not supported in 0.2.x.** It remains refused and is to be
  removed in the next minor release, not restored in a later 0.2 patch.
- **Live verification remains limited.**
  Before publication the release build served a request from one real
  engine on one GB10. The GPU-at-start behaviour was exercised once on one
  rented x86_64 machine with a discrete card, with a build that differs
  from the published one only in these notes: with the GPU tool made to
  fail, a role whose stored policy has a card refused to start after about
  29 seconds (exit 4) and left its state unchanged; it started normally when
  the tool answered within the retry window or on the next start; a fresh
  state started GPU-less with a warning and migrated once the tool answered.
  A GB10 has unified memory, so that refusal does not arise there. None of
  this covers other recipes, machines or drivers.
  CPU and Fake-engine tests are not qualification. The
  [0.2.1 limits](../operations/release-notes-0.2.1.md#remarks-for-people-upgrading)
  and [0.2.0 limits](../operations/release-notes-0.2.0.md#remarks-for-people-trying-this-release)
  still apply, including incomplete embeddings qualification, llama.cpp
  card/system-memory split support, cold-start windows and conditional cache
  reuse. This patch does not qualify every recipe or hardware combination.
- **The retained-deployment reboot check was done on 0.2.1, not 0.2.2.**
  On one rented x86_64 machine with a discrete 80 GB NVIDIA GPU, Qwen3-0.6B
  and SGLang 0.5.21, 0.1.12 failed both the first and second plain Starts
  after a real reboot; reapplying the document recovered it. After another
  real reboot, 0.2.1 reached Ready and answered a chat request on its first
  plain Start without reapplication or a revision change. This confirms
  that scenario, not repeated-reboot reliability, adopted wakes or the
  original laptop/GB10 recipes. See
  [#302](https://github.com/edurdias/capyctl/issues/302).
- **What to report:** the command and output, `capyctl --version`, role,
  engine name and version, and relevant configuration with secrets removed.
  For GPU startup refusals include whether the stored role requires a GPU
  and the `nvidia-smi` result as the service user. For preflight include its
  JSON report, filesystem type, container status and the version that last
  stopped the role normally.

## Fixes

- **GPU startup preserves accounting when telemetry fails.** Stored GPU
  requirements are retained instead of treating a failed reading as a
  GPU-less machine and re-sizing deployments. A host follows its declared
  device domains; standalone follows its stored generated policy.
- **Normal stops close server and host state.** Server preflight no longer
  needs a recovery start solely because a normally stopped server retained
  its write-ahead log. Refused starts close any state they opened too.
- **Private creation is safe under permissive umasks.** State and
  model-source control files stay private, while model downloads can remain
  readable without permitting other users to write them.
- **The installer checks glibc before placing files.** Archive metadata
  distinguishes strict loader requirements from weak-version warnings.
- **TensorRT-LLM messages no longer promise support in 0.2.x.**
