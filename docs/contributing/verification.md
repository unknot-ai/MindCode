# 验证改动

修改代码后，在仓库根目录执行格式检查、静态检查和全部测试：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets
cargo test --workspace
```

测试全部离线：模型由脚本化的 Provider 代替，MCP 服务器由 shell 脚本代替。依赖已在本地缓存时可以追加 `--offline`。
