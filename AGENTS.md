# Crate release cadence

- Roll patch fixes into the next minor release. Commit fixes as they land and include them in that minor's release notes. Skip separate patch tags, releases and deployments.
- During development, use the next minor version with a `-dev` suffix in Cargo.toml and Cargo.lock. Remove the suffix when preparing the stable release.

## Change review

Use Gemini 4 Neon as Crate's adversarial reviewer. In Herdr, start an interactive `agy --model gemini-4-neon-high` helper with the read-only adversary instructions. Keep the independent fresh-context review separate.
