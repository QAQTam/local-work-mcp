import { exec as execCallback } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';
import { promisify } from 'node:util';
import { z } from 'zod';

const execAsync = promisify(execCallback);
const IGNORED_DIRS = new Set(['node_modules', '.git', '.next', 'dist', 'build']);
const MAX_OUTPUT_CHARS = 32000;

function resolveSafePath(workspaceRoot, inputPath = '.') {
  const candidate = path.isAbsolute(inputPath)
    ? path.resolve(inputPath)
    : path.resolve(workspaceRoot, inputPath);
  const rel = path.relative(workspaceRoot, candidate);
  if (rel.startsWith('..') || path.isAbsolute(rel)) {
    throw new Error(`Access denied: "${inputPath}" is outside workspace root (${workspaceRoot})`);
  }
  return candidate;
}

function truncateText(text, maxChars = MAX_OUTPUT_CHARS) {
  if (text.length <= maxChars) return text;
  return `${text.slice(0, maxChars)}\n... [truncated ${text.length - maxChars} chars]`;
}

function textResult(text, isError = false) {
  return {
    content: [{ type: 'text', text }],
    ...(isError ? { isError: true } : {}),
  };
}

export function registerCodingTools(server, config) {
  const { workspaceRoot, enableExec, execTimeoutMs } = config;

  server.tool(
    'list_dir',
    'List files and directories inside the workspace.',
    {
      path: z.string().optional().default('.').describe('Relative path inside workspace (default ".")'),
    },
    async ({ path: dirPath }) => {
      try {
        const absDir = resolveSafePath(workspaceRoot, dirPath);
        const entries = await fs.readdir(absDir, { withFileTypes: true });
        entries.sort((a, b) => Number(b.isDirectory()) - Number(a.isDirectory()) || a.name.localeCompare(b.name));

        const lines = await Promise.all(
          entries.map(async (entry) => {
            const full = path.join(absDir, entry.name);
            if (entry.isDirectory()) return `[DIR]  ${entry.name}/`;
            const stat = await fs.stat(full).catch(() => null);
            const size = stat ? `${stat.size} B` : '? B';
            return `[FILE] ${entry.name} (${size})`;
          })
        );

        return textResult(lines.length ? lines.join('\n') : '(empty directory)');
      } catch (err) {
        return textResult(err.message, true);
      }
    }
  );

  server.tool(
    'find_files',
    'Recursively find files in the workspace matching a substring (case-insensitive).',
    {
      query: z.string().optional().default('').describe('Substring to match against relative file paths'),
      max_results: z.number().int().min(1).max(500).optional().default(100),
    },
    async ({ query, max_results }) => {
      try {
        const results = [];
        const needle = query.toLowerCase();

        async function walk(currentDir) {
          if (results.length >= max_results) return;
          const entries = await fs.readdir(currentDir, { withFileTypes: true });
          for (const entry of entries) {
            if (results.length >= max_results) break;
            if (entry.isDirectory()) {
              if (!IGNORED_DIRS.has(entry.name)) {
                await walk(path.join(currentDir, entry.name));
              }
            } else {
              const full = path.join(currentDir, entry.name);
              const rel = path.relative(workspaceRoot, full).replace(/\\/g, '/');
              if (!needle || rel.toLowerCase().includes(needle)) {
                results.push(rel);
              }
            }
          }
        }

        await walk(workspaceRoot);
        return textResult(results.length ? results.join('\n') : 'No matching files found.');
      } catch (err) {
        return textResult(err.message, true);
      }
    }
  );

  server.tool(
    'read_file',
    'Read a text file with 1-based line numbers. Optionally specify start_line and end_line.',
    {
      path: z.string().describe('File path relative to workspace'),
      start_line: z.number().int().min(1).optional().describe('1-based start line'),
      end_line: z.number().int().min(1).optional().describe('1-based end line (inclusive)'),
    },
    async ({ path: filePath, start_line, end_line }) => {
      try {
        const absFile = resolveSafePath(workspaceRoot, filePath);
        const content = await fs.readFile(absFile, 'utf8');
        const allLines = content.split(/\r?\n/);
        const start = start_line ? Math.max(1, start_line) : 1;
        const end = end_line ? Math.min(allLines.length, end_line) : Math.min(allLines.length, start + 399);

        if (start > allLines.length) {
          return textResult(`File has ${allLines.length} lines; start_line ${start} is out of range.`, true);
        }

        const slice = allLines.slice(start - 1, end).map((line, i) => `${start + i}: ${line}`);
        const header = `File: ${path.relative(workspaceRoot, absFile).replace(/\\/g, '/')} (lines ${start}-${end} of ${allLines.length})`;
        return textResult(truncateText(`${header}\n${slice.join('\n')}`));
      } catch (err) {
        return textResult(err.message, true);
      }
    }
  );

  server.tool(
    'write_file',
    'Create or overwrite a file inside the workspace. Parent directories are created automatically.',
    {
      path: z.string().describe('File path relative to workspace'),
      content: z.string().describe('Full file content to write'),
    },
    async ({ path: filePath, content }) => {
      try {
        const absFile = resolveSafePath(workspaceRoot, filePath);
        await fs.mkdir(path.dirname(absFile), { recursive: true });
        await fs.writeFile(absFile, content, 'utf8');
        return textResult(`Wrote ${Buffer.byteLength(content, 'utf8')} bytes to ${path.relative(workspaceRoot, absFile).replace(/\\/g, '/')}`);
      } catch (err) {
        return textResult(err.message, true);
      }
    }
  );

  server.tool(
    'edit_file',
    'Replace exact target text in a file with replacement text.',
    {
      path: z.string().describe('File path relative to workspace'),
      target: z.string().min(1).describe('Exact text to find'),
      replacement: z.string().describe('Text to replace target with'),
      replace_all: z.boolean().optional().default(false).describe('Replace all occurrences instead of requiring a single match'),
    },
    async ({ path: filePath, target, replacement, replace_all }) => {
      try {
        const absFile = resolveSafePath(workspaceRoot, filePath);
        const original = await fs.readFile(absFile, 'utf8');
        const parts = original.split(target);
        const count = parts.length - 1;

        if (count === 0) {
          return textResult('Target text not found in file.', true);
        }
        if (count > 1 && !replace_all) {
          return textResult(`Target text matched ${count} times. Provide more context or set replace_all=true.`, true);
        }

        const updated = replace_all ? parts.join(replacement) : original.replace(target, replacement);
        await fs.writeFile(absFile, updated, 'utf8');
        return textResult(`Edited ${path.relative(workspaceRoot, absFile).replace(/\\/g, '/')} (${replace_all ? count : 1} replacement(s)).`);
      } catch (err) {
        return textResult(err.message, true);
      }
    }
  );

  if (enableExec) {
    server.tool(
      'exec',
      'Execute a shell command inside the workspace directory.',
      {
        command: z.string().min(1).describe('Shell command to execute'),
        cwd: z.string().optional().default('.').describe('Working directory relative to workspace'),
        timeout_ms: z.number().int().min(1000).max(120000).optional().describe('Timeout in milliseconds'),
      },
      async ({ command, cwd, timeout_ms }) => {
        try {
          const absCwd = resolveSafePath(workspaceRoot, cwd);
          const timeout = timeout_ms || execTimeoutMs;
          const { stdout, stderr } = await execAsync(command, {
            cwd: absCwd,
            timeout,
            maxBuffer: 4 * 1024 * 1024,
            windowsHide: true,
          });
          const out = [
            stdout ? `STDOUT:\n${stdout}` : '',
            stderr ? `STDERR:\n${stderr}` : '',
          ]
            .filter(Boolean)
            .join('\n\n');
          return textResult(truncateText(out || '(command exited 0 with no output)'));
        } catch (err) {
          const out = [
            `Exit code: ${err.code ?? 'error'}`,
            err.stdout ? `STDOUT:\n${err.stdout}` : '',
            err.stderr ? `STDERR:\n${err.stderr}` : '',
            !err.stdout && !err.stderr ? err.message : '',
          ]
            .filter(Boolean)
            .join('\n\n');
          return textResult(truncateText(out), true);
        }
      }
    );
  }
}
