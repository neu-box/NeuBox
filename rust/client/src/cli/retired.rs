use super::App;
use super::output::OutputField;

impl<'a> App<'a> {
    pub(crate) fn run_retired_terminal_command(&mut self, command: &str) -> i32 {
        let mut advice = "neubox submit --wait --device-num N -- <command>";
        match command {
            "status" | "st" => {
                advice = "neubox tasks 查看任务，neubox submit 提交新任务；本机节点用 neubox node status";
            }
            "release" | "r" => {
                advice = "已有历史沙盒由 Worker 收尾；新的持卡工作请用 neubox submit";
            }
            _ => {}
        }
        self.print_error(
            "interactive_terminal_removed",
            &format!(
                "交互终端命令 neubox {} 已移除，不再为终端或任意 PID 创建/加入沙盒；请改用：{}",
                command, advice
            ),
        );
        if !self.json_output {
            super::output::print_fields_to(&mut self.err_out, &[OutputField::new("hint", advice)]);
        }
        2
    }
}
