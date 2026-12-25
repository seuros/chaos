# alcatraz-linux

This crate provides the Linux implementation selected by the `alcatraz` facade:

- `chaos sandbox` prepares a command with separate filesystem and network policies.
- The `alcatraz` executable and the `alcatraz` entry point in `chaos` use the
  same `run_main()` implementation.

**Current Behavior**
- For saved settings, select a named `[permissions.<name>]` profile with `default_permissions`. Do not combine a profile with a command-line sandbox override.
- Landlock is the Linux filesystem sandbox pipeline.
- The helper applies `PR_SET_NO_NEW_PRIVS` and a seccomp network filter
  in-process.
- Protected writable-root subpath carveouts such as `.git`, resolved `gitdir:`,
  and `.chaos` are not currently enforced by the pure-Rust Linux backend.
- Split filesystem policies that need direct runtime carveouts are rejected
  instead of being silently approximated.
- In managed proxy mode, the helper fails closed unless loopback proxy
  environment variables are present.
- Managed proxy mode permits local Unix sockets and restricts outbound TCP
  connections to the configured proxy ports.
