pub mod ascendguard;
pub mod config;
pub mod driver;
pub mod http;
pub mod nvidiaguard;
pub mod ocispec;
pub mod output;

/// Go's `strings.Join` formatting for a string slice, used in error messages.
pub fn go_slice(values: &[String]) -> String {
    format!("[{}]", values.join(" "))
}

pub fn go_int_slice(values: &[i64]) -> String {
    let parts: Vec<String> = values.iter().map(|value| value.to_string()).collect();
    format!("[{}]", parts.join(" "))
}
