# Security Policy / 安全策略

## Supported versions / 支持版本

Only the latest release on `main` receives security fixes.
仅 `main` 上的最新版本接收安全修复。

| Version | Supported |
| ------- | --------- |
| 0.2.x   | Yes       |
| < 0.2   | No        |

## Reporting a vulnerability / 报告漏洞

Please do **not** open a public issue for security problems.
请不要在公开 issue 中披露安全问题。

Use GitHub's private vulnerability reporting:
使用 GitHub 私密漏洞报告：

<https://github.com/isostress-ai/mini-harness/security/advisories/new>

Or open the repository **Security** tab and choose **Report a vulnerability**.
或在仓库 **Security** 页面选择 **Report a vulnerability**。

Please include:

- affected version or commit;
- a minimal reproduction (plugin, manifest, config, or CLI command);
- the expected and actual behavior;
- any relevant logs, with API keys and other secrets removed.

我们会在收到报告后尽快确认并评估影响；修复发布前请保持报告私密。

## Scope / 范围

In scope:

- the `mini-harness` kernel, CLI, plugin host, sessions, audit and report crates;
- bundled official plugins under `crates/plugins/` and `mini-harness-ext`;
- `plugin-sdk` protocol and the `plugins/` manifests.

Out of scope:

- the behavior of the model or provider you connect to;
- third-party plugins or forks, unless the issue is caused by a kernel or SDK flaw;
- missing hardening that is already documented as a known limitation.

## Security model / 安全模型

See the “安全说明” section of [README.md](README.md) for the trust boundaries:
API keys stay in process memory, plugins run as trusted code under the same user,
and the permission plugin is a confirmation layer rather than a sandbox.
