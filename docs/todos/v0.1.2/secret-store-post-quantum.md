# Secret store post-quantum key

- [ ] In the release after the one that ships the post-quantum migration, remove the classic X25519 path from `src/secrets.rs` (`StoreIdentity::Classic`, `KeyFile.classic`, `migrate_to_post_quantum`, the `tests/fixtures/age-0.11` tests) and fail an open whose age key is a classic identity with an error naming `acps reset`.
