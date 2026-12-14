# Deployed workspace v1 read contract

[workspace-v1.json](workspace-v1.json) is synthetic: it contains the deployed cache fields, a pre-Situation Room layout, disabled-host entries, and a deletion tombstone. It has no real host or credential.

[workspace-v1-expected.json](workspace-v1-expected.json) was frozen by opening the fixture in a temporary directory with the `Store` from `v0.4.9` commit `08c26e65edc47968a8c848253e49ab9dd792a08f`, then projecting its normalized tab selection, pin/project metadata, and enabled-host offline inventory in configured order. No network calls were made. The Rust projection never exports stored targets, presets, notes, or cached operation flags, and never writes or migrates its input. It is not the writable workspace model.
