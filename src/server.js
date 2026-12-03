import fs from 'node:fs';
import https from 'node:https';
import path from 'node:path';
import express from 'express';
import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { StreamableHTTPServerTransport } from '@modelcontextprotocol/sdk/server/streamableHttp.js';
import { loadConfig } from './config.js';
import { createOAuthRouter } from './oauth.js';
import { registerCodingTools } from './tools.js';

const config = loadConfig();
const app = express();
app.set('trust proxy', true);
app.use(express.json({ limit: '4mb' }));
app.use((req, res, next) => {
  res.on('finish', () => {
    console.log(`[${new Date().toISOString()}] ${req.method} ${req.originalUrl} -> ${res.statusCode}`);
  });
  next();
});

const { router: oauthRouter, requireBearerAuth } = createOAuthRouter(config);
app.use(oauthRouter);

app.get('/health', (_req, res) => {
  res.json({ ok: true, workspaceRoot: config.workspaceRoot });
});

app.all('/mcp', requireBearerAuth, async (req, res) => {
  const server = new McpServer({
    name: 'local-gemini-mcp',
    version: '1.0.0',
  });
  registerCodingTools(server, config);

  const transport = new StreamableHTTPServerTransport({
    sessionIdGenerator: undefined,
  });

  res.on('close', () => {
    transport.close().catch(() => {});
    server.close().catch(() => {});
  });

  try {
    await server.connect(transport);
    await transport.handleRequest(req, res, req.body);
  } catch (err) {
    console.error('MCP request error:', err);
    if (!res.headersSent) {
      res.status(500).json({ error: 'internal_server_error' });
    }
  }
});

const hasTls = Boolean(config.tlsCertPath && config.tlsKeyPath);
const bindHost = config.host || (hasTls ? '0.0.0.0' : '127.0.0.1');
const protocol = hasTls ? 'https' : 'http';

const onListen = () => {
  console.log('\n=== Local Gemini MCP Server ===');
  console.log(`Listening on:      ${protocol}://${bindHost}:${config.port}/mcp`);
  console.log(`Workspace Root:    ${config.workspaceRoot}`);
  console.log(`Exec Tool Enabled: ${config.enableExec}`);
  console.log('\n--- Gemini App OAuth 配置 ---');
  console.log(`OAuth 客户端 ID:   ${config.clientId}`);
  console.log(`OAuth 客户端密钥: ${config.clientSecret}`);
  console.log(`本地授权密码:      ${config.approvalPassword}`);
  console.log('\n提示: 可编辑 .mcp-config.json 修改工作目录、端口、TLS 证书或密钥。');
  console.log('==============================\n');
};

if (hasTls) {
  const cert = fs.readFileSync(path.resolve(config.tlsCertPath));
  const key = fs.readFileSync(path.resolve(config.tlsKeyPath));
  https.createServer({ cert, key }, app).listen(config.port, bindHost, onListen);
} else {
  app.listen(config.port, bindHost, onListen);
}
