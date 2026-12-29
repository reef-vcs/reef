section: Upgrading

- A `reef-policy.toml` that names the `budget` evidence kind in `[[require]] kinds`, `[targets]` or `[[transfer]] kinds` no longer loads: `budget` is a person's raise of a spending budget, not a check's evidence (#468). A destination with such a policy is `invalid_policy` and lands nothing, its own fix included. Land the fix before you upgrade; if you already have, commit it to the destination by hand (`reef policy check` lists each place).
