# Native commands

This crate uses Rust with no_std and alloc. It never starts an ELF binary or
delegates work to a host. The computation here is native Rust, separate from
the program stream interfaces.

* Package entry point `invoke(&[u8]) -> Option<Vec<u8>>` returns None only
  for an unowned command. The final dispatcher `dispatch(&[u8]) -> Vec<u8>`
  reports status 127 for an unknown command.
* A UTF-8 JSON request contains v (1), argv (including command name), cwd
  (absolute), env (string map), stdin_b64, files (absolute paths mapped to
  mode and data_b64), and dirs (absolute paths mapped to integer modes).
  Base64 uses the padded standard alphabet. The caller supplies just the
  required inputs. Missing parents in a sparse request have mode 0755.
* A response contains v (1), status, stdout_b64, stderr_b64, writes (same
  shape as files), mkdirs (same shape as dirs) and removes (absolute paths).
  Writes include mode changes. Consumers must check status even with deltas.
* The kernel-facing API is `Session::run`. Keep one session per isolated
  worker and pass a Workspace implementing point lookups and scoped updates.
  Command names, arguments, input and results have bounded sizes. Workspaces
  signal cancellation through cancelled(). The wire adapter holds no global
  session or file state.

Run `cargo test --locked -p wagent-native-core` for working examples. The
shell subset is under development. Recursive script entry, pipelines, basic
redirection, status tests and permission changes use the same command API.
