import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import express from 'express';

const TOKENS_PATH = path.resolve(process.cwd(), '.mcp-tokens.json');
const ACCESS_TOKEN_TTL_MS = 7 * 24 * 60 * 60 * 1000;
const REFRESH_TOKEN_TTL_MS = 30 * 24 * 60 * 60 * 1000;
const AUTH_CODE_TTL_MS = 2 * 60 * 1000;

function escapeHtml(str = '') {
  return String(str)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

function safeEqual(a, b) {
  const bufA = Buffer.from(String(a || ''), 'utf8');
  const bufB = Buffer.from(String(b || ''), 'utf8');
  if (bufA.length !== bufB.length) return false;
  return crypto.timingSafeEqual(bufA, bufB);
}

export function getOrigin(req, config) {
  if (config.publicOrigin) {
    return config.publicOrigin.replace(/\/+$/, '');
  }
  const forwardedProto = req.headers['x-forwarded-proto'];
  const proto = forwardedProto ? String(forwardedProto).split(',')[0].trim() : req.protocol;
  const forwardedHost = req.headers['x-forwarded-host'];
  const host = forwardedHost ? String(forwardedHost).split(',')[0].trim() : req.get('host');
  return `${proto}://${host}`;
}

class TokenStore {
  constructor() {
    this.accessTokens = new Map();
    this.refreshTokens = new Map();
    this.load();
  }

  load() {
    if (!fs.existsSync(TOKENS_PATH)) return;
    try {
      const data = JSON.parse(fs.readFileSync(TOKENS_PATH, 'utf8'));
      const now = Date.now();
      for (const [k, v] of Object.entries(data.accessTokens || {})) {
        if (v.expiresAt > now) this.accessTokens.set(k, v);
      }
      for (const [k, v] of Object.entries(data.refreshTokens || {})) {
        if (v.expiresAt > now) this.refreshTokens.set(k, v);
      }
    } catch {
      // Ignore corrupt token cache
    }
  }

  save() {
    const payload = {
      accessTokens: Object.fromEntries(this.accessTokens),
      refreshTokens: Object.fromEntries(this.refreshTokens),
    };
    fs.writeFileSync(TOKENS_PATH, JSON.stringify(payload, null, 2), 'utf8');
  }

  issueTokens(clientId, scope) {
    const now = Date.now();
    const accessToken = crypto.randomBytes(32).toString('base64url');
    const refreshToken = crypto.randomBytes(32).toString('base64url');
    this.accessTokens.set(accessToken, {
      clientId,
      scope,
      expiresAt: now + ACCESS_TOKEN_TTL_MS,
    });
    this.refreshTokens.set(refreshToken, {
      clientId,
      scope,
      expiresAt: now + REFRESH_TOKEN_TTL_MS,
    });
    this.save();
    return {
      access_token: accessToken,
      token_type: 'Bearer',
      expires_in: Math.floor(ACCESS_TOKEN_TTL_MS / 1000),
      refresh_token: refreshToken,
      scope,
    };
  }

  verifyAccessToken(token) {
    const record = this.accessTokens.get(token);
    if (!record) return null;
    if (record.expiresAt <= Date.now()) {
      this.accessTokens.delete(token);
      this.save();
      return null;
    }
    return record;
  }

  consumeRefreshToken(token) {
    const record = this.refreshTokens.get(token);
    if (!record) return null;
    this.refreshTokens.delete(token);
    if (record.expiresAt <= Date.now()) {
      this.save();
      return null;
    }
    return record;
  }
}

function parseClientCredentials(req) {
  const authHeader = req.headers.authorization || '';
  if (authHeader.startsWith('Basic ')) {
    const decoded = Buffer.from(authHeader.slice(6), 'base64').toString('utf8');
    const idx = decoded.indexOf(':');
    if (idx !== -1) {
      return {
        clientId: decodeURIComponent(decoded.slice(0, idx)),
        clientSecret: decodeURIComponent(decoded.slice(idx + 1)),
      };
    }
  }
  return {
    clientId: req.body?.client_id || '',
    clientSecret: req.body?.client_secret || '',
  };
}

function renderAuthorizePage({
  clientId,
  redirectUri,
  state,
  scope,
  codeChallenge,
  codeChallengeMethod,
  error = '',
}) {
  return `<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Local Gemini MCP 授权</title>
  <style>
    body { font-family: system-ui, -apple-system, sans-serif; background: #111827; color: #f9fafb; display: flex; align-items: center; justify-content: center; min-height: 100vh; margin: 0; }
    .card { background: #1f2937; border: 1px solid #374151; border-radius: 12px; padding: 28px; width: 100%; max-width: 420px; box-shadow: 0 20px 40px rgba(0,0,0,0.4); }
    h1 { font-size: 20px; margin: 0 0 12px; }
    p { font-size: 14px; color: #d1d5db; line-height: 1.5; margin: 0 0 16px; }
    .meta { background: #111827; border-radius: 8px; padding: 12px; font-size: 12px; color: #9ca3af; margin-bottom: 18px; word-break: break-all; }
    label { display: block; font-size: 13px; margin-bottom: 6px; color: #e5e7eb; }
    input[type="password"] { width: 100%; box-sizing: border-box; padding: 10px 12px; border-radius: 8px; border: 1px solid #4b5563; background: #111827; color: #fff; font-size: 14px; margin-bottom: 16px; }
    button { width: 100%; padding: 10px 16px; border: none; border-radius: 8px; background: #3b82f6; color: #fff; font-size: 14px; font-weight: 600; cursor: pointer; }
    button:hover { background: #2563eb; }
    .error { background: rgba(239,68,68,0.15); border: 1px solid #ef4444; color: #fca5a5; padding: 10px; border-radius: 8px; font-size: 13px; margin-bottom: 14px; }
  </style>
</head>
<body>
  <div class="card">
    <h1>授权访问本地 MCP 工作区</h1>
    <p>应用请求连接你的本地电脑工具（文件读写与命令执行）。请输入你在本地终端看到的 <strong>Approval Password</strong> 以批准连接。</p>
    <div class="meta">
      <div><strong>Client ID:</strong> ${escapeHtml(clientId)}</div>
      <div><strong>Scope:</strong> ${escapeHtml(scope || 'mcp:tools')}</div>
      <div><strong>Redirect:</strong> ${escapeHtml(redirectUri)}</div>
    </div>
    ${error ? `<div class="error">${escapeHtml(error)}</div>` : ''}
    <form method="POST" action="/oauth/authorize">
      <input type="hidden" name="client_id" value="${escapeHtml(clientId)}" />
      <input type="hidden" name="redirect_uri" value="${escapeHtml(redirectUri)}" />
      <input type="hidden" name="state" value="${escapeHtml(state)}" />
      <input type="hidden" name="scope" value="${escapeHtml(scope)}" />
      <input type="hidden" name="code_challenge" value="${escapeHtml(codeChallenge)}" />
      <input type="hidden" name="code_challenge_method" value="${escapeHtml(codeChallengeMethod)}" />
      <label for="password">本地授权密码 (Approval Password)</label>
      <input id="password" name="password" type="password" required autofocus placeholder="输入本地控制台显示的密码" />
      <button type="submit">批准并连接</button>
    </form>
  </div>
</body>
</html>`;
}

export function createOAuthRouter(config) {
  const router = express.Router();
  const tokenStore = new TokenStore();
  const authCodes = new Map();

  router.use(express.urlencoded({ extended: false }));

  const protectedResourceMetadata = (req, res) => {
    const origin = getOrigin(req, config);
    res.json({
      resource: `${origin}/mcp`,
      authorization_servers: [origin],
      bearer_methods_supported: ['header'],
      scopes_supported: ['mcp:tools'],
    });
  };

  router.get('/.well-known/oauth-protected-resource', protectedResourceMetadata);
  router.get('/.well-known/oauth-protected-resource/mcp', protectedResourceMetadata);

  router.get('/.well-known/oauth-authorization-server', (req, res) => {
    const origin = getOrigin(req, config);
    res.json({
      issuer: origin,
      authorization_endpoint: `${origin}/oauth/authorize`,
      token_endpoint: `${origin}/oauth/token`,
      response_types_supported: ['code'],
      grant_types_supported: ['authorization_code', 'refresh_token'],
      code_challenge_methods_supported: ['S256'],
      token_endpoint_auth_methods_supported: ['client_secret_post', 'client_secret_basic', 'none'],
      scopes_supported: ['mcp:tools'],
    });
  });

  router.get('/oauth/authorize', (req, res) => {
    const {
      client_id: clientId = '',
      redirect_uri: redirectUri = '',
      response_type: responseType = '',
      state = '',
      scope = 'mcp:tools',
      code_challenge: codeChallenge = '',
      code_challenge_method: codeChallengeMethod = '',
    } = req.query;

    if (responseType !== 'code' || !redirectUri || !safeEqual(clientId, config.clientId)) {
      return res.status(400).send('Invalid client_id, response_type, or redirect_uri.');
    }

    res.type('html').send(
      renderAuthorizePage({
        clientId,
        redirectUri,
        state,
        scope,
        codeChallenge,
        codeChallengeMethod,
      })
    );
  });

  router.post('/oauth/authorize', (req, res) => {
    const {
      client_id: clientId = '',
      redirect_uri: redirectUri = '',
      state = '',
      scope = 'mcp:tools',
      code_challenge: codeChallenge = '',
      code_challenge_method: codeChallengeMethod = '',
      password = '',
    } = req.body;

    if (!redirectUri || !safeEqual(clientId, config.clientId)) {
      return res.status(400).send('Invalid authorization request.');
    }

    if (!safeEqual(password, config.approvalPassword)) {
      return res.status(403).type('html').send(
        renderAuthorizePage({
          clientId,
          redirectUri,
          state,
          scope,
          codeChallenge,
          codeChallengeMethod,
          error: '密码错误，请检查本地控制台输出的 Approval Password。',
        })
      );
    }

    const code = crypto.randomBytes(24).toString('base64url');
    authCodes.set(code, {
      clientId,
      redirectUri,
      codeChallenge,
      codeChallengeMethod,
      scope,
      expiresAt: Date.now() + AUTH_CODE_TTL_MS,
    });

    const target = new URL(redirectUri);
    target.searchParams.set('code', code);
    if (state) target.searchParams.set('state', state);
    return res.redirect(302, target.toString());
  });

  router.post('/oauth/token', (req, res) => {
    const { clientId, clientSecret } = parseClientCredentials(req);
    if (!safeEqual(clientId, config.clientId) || !safeEqual(clientSecret, config.clientSecret)) {
      return res.status(401).json({ error: 'invalid_client' });
    }

    const grantType = req.body?.grant_type;

    if (grantType === 'authorization_code') {
      const { code = '', redirect_uri: redirectUri = '', code_verifier: codeVerifier = '' } = req.body || {};
      const record = authCodes.get(code);
      authCodes.delete(code);

      if (!record || record.expiresAt <= Date.now()) {
        return res.status(400).json({ error: 'invalid_grant', error_description: 'Code expired or invalid' });
      }
      if (!safeEqual(record.clientId, clientId) || record.redirectUri !== redirectUri) {
        return res.status(400).json({ error: 'invalid_grant', error_description: 'Redirect URI mismatch' });
      }

      if (record.codeChallenge) {
        if (record.codeChallengeMethod && record.codeChallengeMethod !== 'S256') {
          return res.status(400).json({ error: 'invalid_request', error_description: 'Only S256 PKCE supported' });
        }
        const computed = crypto.createHash('sha256').update(String(codeVerifier)).digest('base64url');
        if (!safeEqual(computed, record.codeChallenge)) {
          return res.status(400).json({ error: 'invalid_grant', error_description: 'PKCE verification failed' });
        }
      }

      return res.json(tokenStore.issueTokens(clientId, record.scope));
    }

    if (grantType === 'refresh_token') {
      const refreshToken = req.body?.refresh_token || '';
      const record = tokenStore.consumeRefreshToken(refreshToken);
      if (!record || !safeEqual(record.clientId, clientId)) {
        return res.status(400).json({ error: 'invalid_grant' });
      }
      return res.json(tokenStore.issueTokens(clientId, record.scope));
    }

    return res.status(400).json({ error: 'unsupported_grant_type' });
  });

  const requireBearerAuth = (req, res, next) => {
    const authHeader = req.headers.authorization || '';
    const token = authHeader.startsWith('Bearer ') ? authHeader.slice(7).trim() : '';
    const verified = token ? tokenStore.verifyAccessToken(token) : null;

    if (!verified) {
      const origin = getOrigin(req, config);
      res.setHeader(
        'WWW-Authenticate',
        `Bearer resource_metadata="${origin}/.well-known/oauth-protected-resource"`
      );
      return res.status(401).json({ error: 'unauthorized' });
    }

    req.auth = verified;
    return next();
  };

  return { router, requireBearerAuth };
}
