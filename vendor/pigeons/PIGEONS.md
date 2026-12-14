# Pigeons component

Weviar bundles `pigeons v0.2.4-weviar.1`, built from
[n0-computer/pigeons](https://github.com/n0-computer/pigeons) commit
`3a3641cf0c7cd9e99ee059988b8435895ff3f883` (upstream v0.2.4).

The source repository's `vendor/pigeons/relay-proxy.patch` adds the explicit
`WEVIAR_RELAY_PROXY` HTTP(S) proxy setting through Iroh's existing endpoint builder and identifies this
component revision in `pigeons version`. Unset means upstream routing behavior.
This is a Weviar component revision, not an upstream Pigeons release.

The upstream Cargo.toml and Cargo.lock remain unchanged. Builds use `--locked`;
the pinned lock retains Iroh, Noq, Noq-proto and Noq-udp 1.5.0. The node's existing
`tools/build-node-release.py --build-native` builds this component. Its source
commit, patch digest and resulting binary digest are recorded in `app/build.json`.

Pigeons is copyright its upstream authors and distributed under MIT OR Apache-2.0.
The unmodified upstream licenses accompany this file as `PIGEONS-LICENSE-MIT.txt`
and `PIGEONS-LICENSE-APACHE.txt`.
