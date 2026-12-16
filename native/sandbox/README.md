# 沙盒

[用户态程序](../../crates/sandbox)使用 Rust 调用 libbpf 和 cgroup v2。
本目录保留 eBPF C 程序、共享策略头文件和无需 root 的策略测试。

```bash
make -C native/sandbox bpf test-bpf
make -C native/sandbox all test
```

第一条命令只构建内核程序并测试共享策略。第二条还构建并测试 Rust 沙盒。
部署路径和设备预留语义见[沙盒说明](../../docs/sandbox.md)。
