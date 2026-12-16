use super::App;

impl<'a> App<'a> {
    pub(crate) fn usage_error(&mut self, message: &str) -> i32 {
        self.print_error("usage_error", &format!("参数错误: {}", message));
        2
    }

    pub(crate) fn request_error(&mut self, error: &str) -> i32 {
        self.print_error(
            "worker_request_failed",
            &format!("请求 Worker 失败: {}", error),
        );
        1
    }

    pub(crate) fn internal_error(&mut self, code: &str, error: &str) -> i32 {
        self.print_error(code, error);
        1
    }

    pub(crate) fn print_error(&mut self, code: &str, message: &str) {
        if self.json_output {
            let value = serde_json::json!({
                "code": code,
                "error": message,
            });
            let _ = self.print_json_value_to_err(&value);
            return;
        }
        super::output::print_fields_to(
            &mut self.err_out,
            &[super::output::OutputField::new("error", message)],
        );
    }

    pub(crate) fn print_warning(&mut self, code: &str, message: &str) {
        if self.json_output {
            let value = serde_json::json!({
                "code": code,
                "warning": message,
            });
            let _ = self.print_json_value_to_err(&value);
            return;
        }
        super::output::print_fields_to(
            &mut self.err_out,
            &[super::output::OutputField::new("warning", message)],
        );
    }

    fn print_json_value_to_err(&mut self, value: &serde_json::Value) -> Result<(), String> {
        let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
        let text = super::output::escape_unicode_line_separators(&text);
        use std::io::Write;
        let _ = self.err_out.write_all(text.as_bytes());
        let _ = self.err_out.write_all(b"\n");
        Ok(())
    }
}
