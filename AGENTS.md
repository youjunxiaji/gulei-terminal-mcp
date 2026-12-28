# gulei-terminal-mcp 项目规则

## 必读代码地图与演进记录

- 在本仓库熟悉代码、排查问题、重构或新增功能前，先阅读代码地图 Skill [.agents/skills/gulei-terminal-mcp/SKILL.md](.agents/skills/gulei-terminal-mcp/SKILL.md) 与演进记录 [AI_FEEDBACK.md](AI_FEEDBACK.md)，重点关注模块职责、设计不变量、「待评估改进方向」与已沉淀的平台踩坑备忘，避免重复踩坑。

## 反馈与回写纪律

- 在真实运维或测试中发现本工具的缺陷、边界问题或改进建议时，必须按 [AI_FEEDBACK.md](AI_FEEDBACK.md) 中的格式补充记录。
- 完成问题修复、行为调整或采纳待评估建议后，必须同步更新 [AI_FEEDBACK.md](AI_FEEDBACK.md)（将已处理项归档至「审计与修复记录」，写清根因、修法、平台踩坑结论与验证结果）。
- 调整模块职责、新增工具或改动核心不变量后，同步更新 [.agents/skills/gulei-terminal-mcp/SKILL.md](.agents/skills/gulei-terminal-mcp/SKILL.md)。

## 改动验证

- 任何源码改动交付前必须通过全部校验并保证零错误、零警告：
    - `cargo fmt --check`
    - `cargo check --all-targets --locked`
    - `cargo clippy --all-targets --locked -- -D warnings`
    - `cargo test --locked`

## 本机运行产物与 Release 构建约定

- 若本机 MCP 客户端直接运行 `target/release/gulei-terminal-mcp`，严禁在仓库中随意执行 `cargo clean` 清理 `target/release/`。
- 日常开发与排查仅在 debug 模式下验证，未通过全部校验与测试的改动不得编译覆盖 Release 产物。
- 改动全部校验通过并经确认需要生效后，执行 `cargo build --release --locked` 更新产物，并提示用户重启会话以切换到新版二进制。
