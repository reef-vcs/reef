// Shared by `build.rs` and `tests/store_options.rs` (R4.01 PR 1, ADR 0127
// decisions 1 and 4): the option checks and access table for the
// `reef.store.v1` package. `include!`d by both, so it uses only
// `prost-reflect` and the standard library, imported inside the function so
// the including module's imports are untouched. `build.rs` also checks
// `reef.api.v1`'s methods; the store package's rules live here because a
// test runs them directly on a fixture.

// The store package's name.
const STORE_PACKAGE: &str = "reef.store.v1";

// Every `reef.store.v1` method's options: `(reef.api.v1.access)` set to a
// non-unspecified level, and `idempotency_level` either `NO_SIDE_EFFECTS` or
// `IDEMPOTENT`. Returns the sorted `(path, access)` table as Rust source
// (`store_access.rs`), or every problem found, naming each method.
fn check_store_methods(pool: &prost_reflect::DescriptorPool) -> Result<String, String> {
    use std::fmt::Write as _;

    use prost_reflect::Value;
    use prost_reflect::prost_types::MethodOptions;
    use prost_reflect::prost_types::method_options::IdempotencyLevel;

    let extension = pool
        .get_extension_by_name("reef.api.v1.access")
        .ok_or_else(|| "reef.api.v1.access is not defined".to_owned())?;
    let mut rows = Vec::new();
    let mut missing_access = Vec::new();
    let mut missing_idempotency = Vec::new();
    for service in pool
        .services()
        .filter(|service| service.package_name() == STORE_PACKAGE)
    {
        for method in service.methods() {
            let path = format!("/{}/{}", service.full_name(), method.name());
            let options = method.options();
            match options.get_extension(&extension).as_ref() {
                Value::EnumNumber(number) if options.has_extension(&extension) && *number != 0 => {
                    rows.push((path.clone(), *number));
                }
                _ => missing_access.push(path.clone()),
            }
            let idempotency = method
                .method_descriptor_proto()
                .options
                .as_ref()
                .map(MethodOptions::idempotency_level);
            if !matches!(
                idempotency,
                Some(IdempotencyLevel::NoSideEffects | IdempotencyLevel::Idempotent)
            ) {
                missing_idempotency.push(path);
            }
        }
    }
    if !missing_access.is_empty() || !missing_idempotency.is_empty() {
        let mut problems = Vec::new();
        if !missing_access.is_empty() {
            problems.push(format!(
                "these reef.store.v1 methods set no `(reef.api.v1.access)` (ADR 0127 decision 4): {}",
                missing_access.join(", ")
            ));
        }
        if !missing_idempotency.is_empty() {
            problems.push(format!(
                "these reef.store.v1 methods set no idempotency_level of NO_SIDE_EFFECTS or IDEMPOTENT (ADR 0127 decision 4): {}",
                missing_idempotency.join(", ")
            ));
        }
        return Err(problems.join("; "));
    }
    rows.sort();
    let mut out = String::from("&[\n");
    for (path, access) in rows {
        writeln!(out, "    ({path:?}, {access}),").map_err(|error| error.to_string())?;
    }
    out.push(']');
    Ok(out)
}
