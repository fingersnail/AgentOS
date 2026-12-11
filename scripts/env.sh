# Select the configured offline installation when one is supplied.
if [[ -z ${AGENT_OS_TOOLCHAIN_DIR:-} ]]; then
  return 0
fi
export RUSTUP_HOME="$AGENT_OS_TOOLCHAIN_DIR/rustup"
export CARGO_HOME="$AGENT_OS_TOOLCHAIN_DIR/cargo"
case ":$PATH:" in
  *":$CARGO_HOME/bin:"*) ;;
  *) export PATH="$CARGO_HOME/bin:$PATH" ;;
esac

# The shared installation is named nightly. Use it for the pinned date only
# when rustup's installed distribution manifest identifies that exact release.
agent_os_pin=$(sed -n 's/^channel = "\(nightly-[0-9-]*\)"$/\1/p' "$(dirname "${BASH_SOURCE[0]}")/../rust-toolchain.toml")
agent_os_manifest="$RUSTUP_HOME/toolchains/nightly-x86_64-unknown-linux-gnu/lib/rustlib/multirust-channel-manifest.toml"
if [[ -z ${RUSTUP_TOOLCHAIN:-} && -n $agent_os_pin && -f $agent_os_manifest ]] &&
   grep -Fqx "date = \"${agent_os_pin#nightly-}\"" "$agent_os_manifest"; then
  export RUSTUP_TOOLCHAIN=nightly
fi
unset agent_os_pin agent_os_manifest
