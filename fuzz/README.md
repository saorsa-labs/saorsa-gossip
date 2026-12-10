# Fuzz targets

Outside the CI gate. Requires nightly and `cargo-fuzz`:

```sh
cd fuzz && cargo +nightly fuzz run single_sig_decode
```

`single_sig_decode` feeds arbitrary bytes, SGSS-marked bytes and priority-hinted SGSS bytes to `inspect_message_header` and `peek_message_kind` (ADR-016).
