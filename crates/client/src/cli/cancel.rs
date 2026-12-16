use serde::Deserialize;

use crate::api;
use crate::api::path_escape;
use crate::api::query_escape;

use super::App;
use super::options::{null_default, option_value};
use super::output::OutputField;

const CANCEL_USAGE: &str = "用法: neubox cancel <id> [--kind task|acquire]";

#[derive(Default, Deserialize)]
struct CancelResponse {
    #[serde(default, deserialize_with = "null_default")]
    status: String,
    #[serde(default, deserialize_with = "null_default")]
    sandbox_name: String,
}

impl<'a> App<'a> {
    pub(crate) fn run_cancel(&mut self, args: &[String]) -> i32 {
        let mut kind = "task".to_string();
        let mut identifier = String::new();
        let mut index = 0usize;
        while index < args.len() {
            let argument = args[index].clone();
            match argument.as_str() {
                "--kind" => {
                    let value = match option_value(args, &mut index) {
                        Ok(value) => value,
                        Err(error) => return self.usage_error(&error),
                    };
                    kind = value.trim().to_string();
                }
                _ => {
                    if argument.starts_with('-') {
                        return self.usage_error(&format!("未知 cancel 选项: {}", argument));
                    }
                    if !identifier.is_empty() {
                        return self.usage_error(CANCEL_USAGE);
                    }
                    identifier = argument.trim().to_string();
                }
            }
            index += 1;
        }
        if identifier.is_empty() {
            return self.usage_error(CANCEL_USAGE);
        }
        if kind != "task" && kind != "acquire" {
            return self.usage_error("--kind 只能是 task 或 acquire");
        }
        let pid = (self.get_pid)();
        let payload = serde_json::json!({"host_pid": pid});
        let path = format!(
            "/tasks/{}?kind={}",
            path_escape(&identifier),
            query_escape(&kind)
        );
        let (status, raw) = match self.worker.request("DELETE", &path, None, Some(&payload)) {
            Ok(result) => result,
            Err(error) => return self.request_error(&error),
        };
        if api::response_error(status, &raw).is_some() {
            return self.worker_failure(status, &raw);
        }
        if self.json_output {
            let _ = self.print_json(&raw);
            return 0;
        }
        let response: CancelResponse = match api::decode_json(&raw) {
            Ok(response) => response,
            Err(error) => return self.internal_error("invalid_worker_response", &error),
        };
        self.print_cancel_outcome(&kind, &identifier, &response.status, &response.sandbox_name);
        0
    }

    fn print_cancel_outcome(
        &mut self,
        kind: &str,
        identifier: &str,
        status: &str,
        sandbox_name: &str,
    ) {
        let mut fields = vec![
            OutputField::new("result", "cancelled"),
            OutputField::new("id", identifier),
            OutputField::new("kind", kind),
            OutputField::new("state", status),
        ];
        if !sandbox_name.is_empty() {
            fields.push(OutputField::new("sandbox", sandbox_name));
        }
        self.print_fields(&fields);
    }
}
