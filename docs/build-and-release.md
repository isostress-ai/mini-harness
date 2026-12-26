# 构建与发布

本文说明发行包的打包脚本。从源码构建与开发测试见 [README.md](../README.md)。

## 打包发行版

```bash
./scripts/package.sh
```

脚本执行以下步骤：

1. 构建：清空 `dist/`；若 `cargo` 不在 `PATH` 但 `$HOME/.cargo/bin/cargo` 存在则自动加入；保留环境中的 `RUSTFLAGS` 并依次追加路径重映射（`$HOME`→`/build`、`$HOME/.cargo`→`/cargo`；rustc 采用最后匹配的前缀，因此 cargo registry 路径落到 `/cargo`），执行 `cargo build --release --workspace --locked`。
2. 暂存：在 `dist/.staging/` 组装发行包（失败时由 trap 清理），复制 `mini-harness`、`mini-harness-ext`、`plugins/`、`README.md`、`PLUGINS.md`、`LICENSE`，用 `objcopy` 去除二进制中的 `.comment` 段（不可用时回退 `strip`；两者都不可用时告警）。
3. 自检与冒烟：用 `strings` 检查二进制中 `/home/`、`/Users/`、`$HOME` 与当前用户名的命中数均为 0（`/rustc/` 仅记录并允许，属预编译标准库路径）；确认包内文档、`plugins/` 与源码一致；用临时 `--data-dir` 执行 `--version`、`--command plugins`、`--command help`，并确认包内没有 `data/` 或 `config.json`；全部通过后才 `mv` 到最终目录。
4. 归档与校验：用 `tar --owner=0 --group=0 --numeric-owner --mtime=@0 --sort=name` 加 `gzip -n` 生成 `dist/mini-harness-<version>-<os>-<arch>.tar.gz`，条目不带 `./` 前缀；解压后校验属主/时间戳与禁用条目（`.git`、`docs`、`target`、`audit`、`data`），并用 `diff -r` 确认与发行目录一致；最后生成 `dist/mini-harness-<version>-<os>-<arch>.sha256`（18 个包内文件 + tar 包，可用 `sha256sum -c` 校验）。归档条目经过归一化，在相同环境与工具链下重复构建得到相同的 tar 包 sha256。

`<version>` 为工作区版本（根 `Cargo.toml` 的 `[workspace.package] version`，各 crate 继承；脚本用 `cargo pkgid -p mini-harness` 解析，失败时回退解析根 `Cargo.toml`；`scripts/package.sh --print-version` 仅打印版本号、不构建，CI 用它核对脚本解析结果与二进制 `--version` 一致）；`<os>` / `<arch>` 取自 `uname -s` / `uname -m`（如 `linux-x86_64`）。脚本可重复执行，每次都会重建 `dist/`。发行包里 `mini-harness` 与 `plugins/` 同级，无需 `--plugin-dir`；数据默认落在可执行文件旁的 `data/`（`<exe_dir>/data`，在发行包目录内即 `./data/`），解压后可直接运行 `./mini-harness --command help`。
