# Local Gemini MCP

为 **Gemini App（Web / Desktop）** 打造的本地轻量级 Coding Agent MCP 服务，内置 **Streamable HTTP** 与 **OAuth 2.1 (PKCE)** 鉴权，并将文件读写与命令执行限制在指定的本地工作目录内。

## 提供的工具
- `list_dir`: 列出工作区目录内容
- `find_files`: 递归搜索文件名
- `read_file`: 按行号读取文件（支持 `start_line` / `end_line`）
- `write_file`: 创建或覆盖文件
- `edit_file`: 精确字符串替换编辑
- `exec`: 在工作区目录内执行 Shell 命令（可在 `.mcp-config.json` 中关闭）

## 快速启动

1. 启动本地 MCP 服务：
   ```powershell
   npm start
   ```
   首次启动会自动生成 `.mcp-config.json`，并在终端打印：
   - **OAuth 客户端 ID**
   - **OAuth 客户端密钥**
   - **本地授权密码 (Approval Password)**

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
