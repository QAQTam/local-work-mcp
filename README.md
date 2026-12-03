# Local Gemini MCP (Rust + Node.js)

为 **Gemini App（Web / Desktop）** 打造的本地轻量级 Coding Agent MCP 服务，内置 **Streamable HTTP**、**OAuth 2.1 (PKCE)** 鉴权与 **原生 Rustls HTTPS**，并将文件读写与 `bash` 执行限制在指定的本地工作目录内。

## 提供的工具
- `list_dir`: 列出工作区目录内容
- `find_files`: 递归搜索文件名
- `read_file`: 按行号读取文件（支持 `start_line` / `end_line`）
- `write_file`: 创建或覆盖文件
- `edit_file`: 精确字符串替换编辑
- `bash`: 在工作区目录内执行 Bash 命令（可在 `.mcp-config.json` 中设 `enableBash: false` 或启动时加 `--no-bash` 关闭）

## 快速启动（Rust 单文件版，推荐）

```powershell
# 编译（首次）
cargo build --release

# 直接启动（默认读取当前目录 .mcp-config.json）
.\target\release\local-gemini-mcp.exe

# 临时指定任意项目作为工作区
.\target\release\local-gemini-mcp.exe --workspace D:\Projects\my-app
```

> Node.js 基线版仍保留在 `src/*.js`，可用 `npm start` 启动。

2. 暴露公网 HTTPS（绕过 80/443 封锁，推荐 `cloudflared`）：
   ```powershell
   winget install Cloudflare.cloudflared
   cloudflared tunnel --url http://127.0.0.1:3000
   ```
   终端会输出一个 `https://xxxx.trycloudflare.com` 地址。

3. 在 Gemini App 中连接：
   - **MCP 服务器网址**：`https://xxxx.trycloudflare.com/mcp`
   - 展开 **其他设置**：
     - **客户端 ID**：填入控制台输出的 `OAuth 客户端 ID`
     - **客户端密钥**：填入控制台输出的 `OAuth 客户端密钥`
   - 点击 **下一步**，在弹出的授权页面输入控制台输出的 **本地授权密码** 并批准。

## 自定义配置 (`.mcp-config.json`)
- `workspaceRoot`: 改成你想让 Gemini 操作的本地项目目录（如 `D:\\Projects\\my-app`）
- `enableExec`: 设为 `false` 可禁用 `exec` 命令执行，仅保留文件读写
- `port`: 本地监听端口（默认 `3000`，使用原生 HTTPS 时可改为 `8443`）
- `tlsCertPath` / `tlsKeyPath`: 填写阿里云免费 SSL 证书的 `.pem` 与 `.key` 路径后，服务会自动以原生 HTTPS 监听 `0.0.0.0`（无需额外装 Caddy/Nginx）
