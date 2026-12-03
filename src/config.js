import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

const CONFIG_PATH = path.resolve(process.cwd(), '.mcp-config.json');

function randomHex(bytes = 16) {
  return crypto.randomBytes(bytes).toString('hex');
}

export function loadConfig() {
  if (fs.existsSync(CONFIG_PATH)) {
    const raw = fs.readFileSync(CONFIG_PATH, 'utf8');
    const parsed = JSON.parse(raw);
    return {
      port: Number(process.env.PORT || parsed.port || 3000),
      workspaceRoot: path.resolve(process.env.WORKSPACE_ROOT || parsed.workspaceRoot || path.resolve(process.cwd(), 'workspace')),
      clientId: process.env.OAUTH_CLIENT_ID || parsed.clientId,
      clientSecret: process.env.OAUTH_CLIENT_SECRET || parsed.clientSecret,
      approvalPassword: process.env.APPROVAL_PASSWORD || parsed.approvalPassword,
      enableExec: parsed.enableExec !== false,
      execTimeoutMs: Number(parsed.execTimeoutMs || 30000),
      publicOrigin: process.env.PUBLIC_ORIGIN || parsed.publicOrigin || '',
      tlsCertPath: process.env.TLS_CERT_PATH || parsed.tlsCertPath || '',
      tlsKeyPath: process.env.TLS_KEY_PATH || parsed.tlsKeyPath || '',
      host: process.env.HOST || parsed.host || '',
    };
  }

  const defaultWorkspace = path.resolve(process.cwd(), 'workspace');
  fs.mkdirSync(defaultWorkspace, { recursive: true });

  const initialConfig = {
    port: 3000,
    host: '',
    workspaceRoot: defaultWorkspace,
    clientId: `gemini-local-${randomHex(4)}`,
    clientSecret: randomHex(20),
    approvalPassword: randomHex(6),
    enableExec: true,
    execTimeoutMs: 30000,
    publicOrigin: '',
    tlsCertPath: '',
    tlsKeyPath: '',
  };

  fs.writeFileSync(CONFIG_PATH, JSON.stringify(initialConfig, null, 2), 'utf8');
  return initialConfig;
}
