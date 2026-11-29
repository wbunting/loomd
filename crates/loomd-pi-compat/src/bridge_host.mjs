// loomd-pi-compat portable TypeScript/JavaScript Pi extension host + local MCP server.
// Runs in Node.js (v22+ with TypeScript stripping) or Bun, speaking JSONL over stdio to loomd.

import { spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import moduleApi from "node:module";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { fileURLToPath, pathToFileURL } from "node:url";

const PI_AGENT_DIR =
  process.env.PI_CODING_AGENT_DIR || path.join(os.homedir(), ".pi", "agent");
const INITIAL_CWD = process.env.LOOMD_CWD || process.cwd();
const ENABLE_MCP = process.env.LOOMD_MCP_BRIDGE !== "0";

// Minimal TypeBox-compatible JSON Schema builder used when extensions import `typebox` or `@sinclair/typebox`.
const TYPEBOX_SHIM_SOURCE = `
function clean(obj) {
  const out = {};
  for (const [k, v] of Object.entries(obj)) {
    if (v !== undefined) out[k] = v;
  }
  return out;
}
export const Type = {
  Object(properties = {}, options = {}) {
    const required = [];
    const cleanedProps = {};
    for (const [k, v] of Object.entries(properties)) {
      if (v && v.__loomdOptional) {
        const { __loomdOptional, ...rest } = v;
        cleanedProps[k] = rest;
      } else {
        cleanedProps[k] = v;
        required.push(k);
      }
    }
    return clean({
      type: "object",
      properties: cleanedProps,
      required: required.length ? required : undefined,
      additionalProperties: options.additionalProperties,
      description: options.description,
    });
  },
  String(options = {}) { return clean({ type: "string", ...options }); },
  Number(options = {}) { return clean({ type: "number", ...options }); },
  Integer(options = {}) { return clean({ type: "integer", ...options }); },
  Boolean(options = {}) { return clean({ type: "boolean", ...options }); },
  Null(options = {}) { return clean({ type: "null", ...options }); },
  Any(options = {}) { return clean({ ...options }); },
  Unknown(options = {}) { return clean({ ...options }); },
  Array(items, options = {}) { return clean({ type: "array", items, ...options }); },
  Record(_key, value, options = {}) { return clean({ type: "object", additionalProperties: value, ...options }); },
  Optional(schema) { return { ...(schema || {}), __loomdOptional: true }; },
  Union(anyOf, options = {}) { return clean({ anyOf, ...options }); },
  Literal(value, options = {}) { return clean({ const: value, ...options }); },
  Enum(enumObj, options = {}) { return clean({ enum: Object.values(enumObj), ...options }); },
  Unsafe(schema) { return schema || {}; },
};
export default { Type };
`;

const PI_CODING_AGENT_SHIM_SOURCE = `
import os from "node:os";
import path from "node:path";
export function getAgentDir() {
  return process.env.PI_CODING_AGENT_DIR || path.join(os.homedir(), ".pi", "agent");
}
export function convertToLlm(messages) { return messages; }
export function serializeConversation(messages) { return JSON.stringify(messages ?? []); }
export function parseFrontmatter(text) { return { frontmatter: {}, body: text || "" }; }
export default { getAgentDir, convertToLlm, serializeConversation, parseFrontmatter };
`;

const PI_AI_SHIM_SOURCE = `
import crypto from "node:crypto";
export function uuidv7() { return crypto.randomUUID(); }
export function StringEnum(values, options = {}) { return { type: "string", enum: values, ...options }; }
export default { uuidv7, StringEnum };
`;

const PI_TUI_SHIM_SOURCE = `
export function truncateToWidth(str, width) { return String(str || "").slice(0, width); }
export function visibleWidth(str) { return String(str || "").length; }
export class Text { constructor(text = "") { this.text = text; } render() { return [this.text]; } }
export default { truncateToWidth, visibleWidth, Text };
`;

const SHIM_MAP = new Map([
  ["@earendil-works/pi-coding-agent", PI_CODING_AGENT_SHIM_SOURCE],
  ["@mariozechner/pi-coding-agent", PI_CODING_AGENT_SHIM_SOURCE],
  ["@earendil-works/pi-ai", PI_AI_SHIM_SOURCE],
  ["@mariozechner/pi-ai", PI_AI_SHIM_SOURCE],
  ["@earendil-works/pi-tui", PI_TUI_SHIM_SOURCE],
  ["@mariozechner/pi-tui", PI_TUI_SHIM_SOURCE],
  ["@sinclair/typebox", TYPEBOX_SHIM_SOURCE],
  ["typebox", TYPEBOX_SHIM_SOURCE],
]);

if (typeof moduleApi.registerHooks === "function") {
  moduleApi.registerHooks({
    resolve(specifier, context, nextResolve) {
      if (SHIM_MAP.has(specifier)) {
        return {
          url: `loomd-pi-shim://${encodeURIComponent(specifier)}`,
          shortCircuit: true,
        };
      }
      return nextResolve(specifier, context);
    },
    load(url, context, nextLoad) {
      if (url.startsWith("loomd-pi-shim://")) {
        const key = decodeURIComponent(url.slice("loomd-pi-shim://".length));
        const source = SHIM_MAP.get(key) || "export default {};";
        return {
          format: "module",
          source,
          shortCircuit: true,
        };
      }
      // Node refuses built-in TS stripping inside `node_modules/`, where Pi's `npm:` packages live.
      if (
        url.startsWith("file://") &&
        url.includes("/node_modules/") &&
        (url.endsWith(".ts") || url.endsWith(".mts")) &&
        typeof moduleApi.stripTypeScriptTypes === "function"
      ) {
        const raw = fs.readFileSync(fileURLToPath(url), "utf8");
        const stripped = moduleApi.stripTypeScriptTypes(raw, { mode: "strip" });
        return {
          format: "module",
          source: stripped,
          shortCircuit: true,
        };
      }
      return nextLoad(url, context);
    },
  });
}

// --- JSONL IPC with Rust loomd ---
function emit(obj) {
  process.stdout.write(`${JSON.stringify(obj)}\n`);
}

const pendingDialogs = new Map();
let dialogSeq = 1;

function requestDialog(kind, payload) {
  const id = `ext-dlg-${dialogSeq++}`;
  return new Promise((resolve) => {
    pendingDialogs.set(id, resolve);
    emit({
      type: "ui_dialog",
      id,
      kind,
      ...payload,
    });
  });
}

// --- Extension Runtime State ---
const handlers = new Map(); // event -> Array<fn>
const commands = new Map(); // name -> { name, description, handler }
const tools = new Map(); // name -> definition
const mcpServers = new Map(); // name -> config
const warnings = [];
const eventBusListeners = new Map();

function makeContext(cwdOverride) {
  const cwd = cwdOverride || INITIAL_CWD;
  return {
    cwd,
    mode: "rpc",
    hasUI: true,
    isProjectTrusted: () => true,
    isIdle: () => true,
    hasPendingMessages: () => false,
    abort: () => {},
    shutdown: () => {},
    getContextUsage: () => undefined,
    compact: async () => {},
    getSystemPrompt: () => "",
    waitForIdle: async () => {},
    ui: {
      notify(message, level = "info") {
        emit({ type: "ui_notify", level: String(level || "info"), message: String(message ?? "") });
      },
      setStatus(key, text) {
        emit({
          type: "ui_set_status",
          key: String(key),
          text: text === undefined || text === null ? null : String(text),
        });
      },
      setWidget(key, lines, options) {
        const placement =
          options && options.placement === "belowEditor" ? "below_editor" : "above_editor";
        const normalized = Array.isArray(lines) ? lines.map((l) => String(l)) : null;
        emit({
          type: "ui_set_widget",
          key: String(key),
          lines: normalized,
          placement,
        });
      },
      setTitle(title) {
        emit({ type: "ui_set_title", title: String(title ?? "") });
      },
      setEditorText(text) {
        emit({ type: "ui_set_editor_text", text: String(text ?? "") });
      },
      pasteToEditor(text) {
        emit({ type: "ui_set_editor_text", text: String(text ?? "") });
      },
      getEditorText() {
        return "";
      },
      async select(title, options = []) {
        const resp = await requestDialog("select", {
          title: String(title ?? "Select"),
          options: Array.isArray(options) ? options.map(String) : [],
        });
        return resp && resp.response === "value" ? resp.value : undefined;
      },
      async confirm(title, message) {
        const resp = await requestDialog("confirm", {
          title: String(title ?? "Confirm"),
          message: message === undefined ? null : String(message),
        });
        return Boolean(resp && resp.response === "confirmed" && resp.confirmed);
      },
      async input(title, placeholder) {
        const resp = await requestDialog("input", {
          title: String(title ?? "Input"),
          placeholder: placeholder === undefined ? null : String(placeholder),
        });
        return resp && resp.response === "value" ? resp.value : undefined;
      },
      async editor(title, prefill) {
        const resp = await requestDialog("editor", {
          title: String(title ?? "Editor"),
          prefill: prefill === undefined ? null : String(prefill),
        });
        return resp && resp.response === "value" ? resp.value : undefined;
      },
      async custom() {
        return undefined;
      },
      onTerminalInput() {
        return () => {};
      },
      setWorkingMessage() {},
      setWorkingVisible() {},
      setWorkingIndicator() {},
      setHiddenThinkingLabel() {},
      setFooter() {},
      setHeader() {},
      addAutocompleteProvider() {},
      setEditorComponent() {},
      getEditorComponent() { return undefined; },
      setToolsExpanded() {},
      getToolsExpanded() { return false; },
      getAllThemes() { return []; },
      getTheme() { return undefined; },
      setTheme() { return { success: false, error: "not supported in bridge mode" }; },
    },
  };
}

function runExec(command, args = [], options = {}) {
  return new Promise((resolve) => {
    const child = spawn(String(command), Array.isArray(args) ? args.map(String) : [], {
      cwd: options.cwd || INITIAL_CWD,
      env: options.env ? { ...process.env, ...options.env } : process.env,
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    let killed = false;
    let timer = null;
    if (options.timeout && Number.isFinite(options.timeout)) {
      timer = setTimeout(() => {
        killed = true;
        child.kill("SIGTERM");
      }, options.timeout);
    }
    child.stdout.on("data", (d) => { stdout += String(d); });
    child.stderr.on("data", (d) => { stderr += String(d); });
    child.on("error", (err) => {
      if (timer) clearTimeout(timer);
      resolve({ stdout, stderr: stderr || err.message, code: 1, killed });
    });
    child.on("close", (code) => {
      if (timer) clearTimeout(timer);
      resolve({ stdout, stderr, code: code ?? 0, killed });
    });
  });
}

function createPiApi(extName) {
  return {
    on(event, handler) {
      if (typeof handler !== "function") return;
      if (!handlers.has(event)) handlers.set(event, []);
      handlers.get(event).push({ extName, handler });
    },
    registerCommand(name, options) {
      if (!name || !options || typeof options.handler !== "function") return;
      const cleanName = String(name).replace(/^\//, "");
      commands.set(cleanName, {
        name: cleanName,
        description: options.description ? String(options.description) : undefined,
        handler: options.handler,
        extName,
      });
    },
    getCommands() {
      return [...commands.values()].map((c) => ({
        name: c.name,
        description: c.description,
        source: `pi-ext:${c.extName}`,
      }));
    },
    registerTool(def) {
      if (!def || !def.name || typeof def.execute !== "function") return;
      tools.set(String(def.name), { ...def, extName });
    },
    registerMcpServer(name, cfg) {
      if (!name || !cfg) return;
      mcpServers.set(String(name), cfg);
    },
    unregisterMcpServer(name) {
      mcpServers.delete(String(name));
    },
    getMcpServers() {
      return Object.fromEntries(mcpServers.entries());
    },
    sendUserMessage(content, options) {
      const text =
        typeof content === "string"
          ? content
          : Array.isArray(content)
            ? content
                .map((p) => (typeof p === "string" ? p : p?.text || ""))
                .filter(Boolean)
                .join("\n")
            : String(content ?? "");
      if (text.trim()) {
        emit({ type: "send_user_message", content: text, options: options || null });
      }
    },
    sendMessage(message) {
      const text = typeof message?.content === "string" ? message.content : "";
      if (text.trim()) {
        emit({
          type: "ui_notify",
          level: "info",
          message: text,
        });
      }
    },
    exec: runExec,
    appendEntry() {},
    setSessionName() {},
    getSessionName() { return undefined; },
    setLabel() {},
    registerMessageRenderer() {},
    registerMarkdownTransformer() {},
    registerEntryRenderer() {},
    registerToolRenderer() {},
    registerShortcut() {},
    registerFlag() {},
    getActiveTools() { return [...tools.keys()]; },
    getAllTools() { return [...tools.keys()].map((name) => ({ name })); },
    setActiveTools() {},
    async setModel() { return false; },
    getThinkingLevel() { return "medium"; },
    setThinkingLevel() {},
    getSettings() { return {}; },
    registerProvider() {
      warnings.push(`${extName}: registerProvider() is Pi-only and ignored in bridge mode`);
    },
    unregisterProvider() {},
    registerVirtualModel() {},
    unregisterVirtualModel() {},
    events: {
      on(evt, fn) {
        if (!eventBusListeners.has(evt)) eventBusListeners.set(evt, new Set());
        eventBusListeners.get(evt).add(fn);
        return () => eventBusListeners.get(evt)?.delete(fn);
      },
      emit(evt, payload) {
        for (const fn of eventBusListeners.get(evt) || []) {
          try { fn(payload); } catch {}
        }
      },
    },
  };
}

// --- Local Loopback HTTP MCP Server for pi.registerTool() ---
const mcpToken = crypto.randomBytes(24).toString("hex");
let mcpServer = null;
let mcpHttpUrl = null;

function sanitizeSchema(schema) {
  if (!schema || typeof schema !== "object") {
    return { type: "object", properties: {} };
  }
  const cloned = JSON.parse(JSON.stringify(schema));
  if (!cloned.type) cloned.type = "object";
  return cloned;
}

async function handleMcpRpc(msg) {
  const id = msg.id ?? null;
  const method = msg.method || "";
  const params = msg.params || {};

  if (method === "initialize") {
    return {
      jsonrpc: "2.0",
      id,
      result: {
        protocolVersion: params.protocolVersion || "2024-11-05",
        capabilities: { tools: {} },
        serverInfo: { name: "loomd-pi-bridge", version: "0.1.0" },
      },
    };
  }
  if (method === "notifications/initialized" || method === "ping") {
    return id === null ? null : { jsonrpc: "2.0", id, result: {} };
  }
  if (method === "tools/list") {
    const list = [...tools.values()].map((t) => ({
      name: t.name,
      description: [t.description, t.promptSnippet].filter(Boolean).join("\n\n"),
      inputSchema: sanitizeSchema(t.parameters),
    }));
    return { jsonrpc: "2.0", id, result: { tools: list } };
  }
  if (method === "tools/call") {
    const name = params.name;
    const args = params.arguments || {};
    const tool = tools.get(name);
    if (!tool) {
      return {
        jsonrpc: "2.0",
        id,
        error: { code: -32602, message: `Unknown bridged Pi tool: ${name}` },
      };
    }
    try {
      const controller = new AbortController();
      const ctx = makeContext(INITIAL_CWD);
      const res = await tool.execute(
        `mcp-${Date.now()}`,
        args,
        controller.signal,
        undefined,
        ctx,
      );
      const content = Array.isArray(res?.content)
        ? res.content
        : [{ type: "text", text: typeof res === "string" ? res : JSON.stringify(res ?? {}) }];
      return {
        jsonrpc: "2.0",
        id,
        result: {
          content,
          isError: Boolean(res?.isError),
        },
      };
    } catch (err) {
      return {
        jsonrpc: "2.0",
        id,
        result: {
          content: [{ type: "text", text: `Tool error: ${err?.message || String(err)}` }],
          isError: true,
        },
      };
    }
  }
  if (id === null) return null;
  return {
    jsonrpc: "2.0",
    id,
    error: { code: -32601, message: `Method not found: ${method}` },
  };
}

function startMcpHttpServer() {
  if (!ENABLE_MCP || tools.size === 0) return Promise.resolve();
  return new Promise((resolve) => {
    mcpServer = http.createServer((req, res) => {
      if (req.method !== "POST" || req.url !== "/mcp") {
        res.writeHead(404);
        res.end();
        return;
      }
      if (req.headers.authorization !== `Bearer ${mcpToken}`) {
        res.writeHead(401);
        res.end();
        return;
      }
      let body = "";
      req.on("data", (chunk) => { body += chunk; });
      req.on("end", async () => {
        try {
          const msg = JSON.parse(body);
          const reply = await handleMcpRpc(msg);
          const payload = reply ? JSON.stringify(reply) : "";
          res.writeHead(200, {
            "content-type": "application/json",
            "content-length": Buffer.byteLength(payload),
          });
          res.end(payload);
        } catch (err) {
          const payload = JSON.stringify({
            jsonrpc: "2.0",
            id: null,
            error: { code: -32700, message: err?.message || "Invalid JSON" },
          });
          res.writeHead(400, {
            "content-type": "application/json",
            "content-length": Buffer.byteLength(payload),
          });
          res.end(payload);
        }
      });
    });
    mcpServer.listen(0, "127.0.0.1", () => {
      const addr = mcpServer.address();
      if (addr && typeof addr === "object") {
        mcpHttpUrl = `http://127.0.0.1:${addr.port}/mcp`;
      }
      resolve();
    });
  });
}

// --- Load extensions ---
async function loadExtensions(entries) {
  for (const entry of entries) {
    const extPath = entry.path;
    const extName = entry.name || path.basename(extPath, path.extname(extPath));
    try {
      const mod = await import(pathToFileURL(extPath).href);
      const factory = mod.default || mod.activate || mod;
      if (typeof factory === "function") {
        await factory(createPiApi(extName));
      } else {
        warnings.push(`${extName}: no default export function`);
      }
    } catch (err) {
      warnings.push(`${extName}: failed to load (${err?.message || String(err)})`);
    }
  }

  await startMcpHttpServer();

  // Build optional tool usage guidelines from registerTool({ promptSnippet, promptGuidelines })
  const toolGuidelines = [];
  for (const t of tools.values()) {
    const bits = [];
    if (t.promptSnippet) bits.push(String(t.promptSnippet));
    if (Array.isArray(t.promptGuidelines)) {
      for (const g of t.promptGuidelines) bits.push(`- ${g}`);
    }
    if (bits.length > 0) {
      toolGuidelines.push(`Tool \`${t.name}\`:\n${bits.join("\n")}`);
    }
  }

  const stdioMcp = [];
  for (const [name, cfg] of mcpServers.entries()) {
    if (cfg && typeof cfg.command === "string") {
      stdioMcp.push({
        name,
        command: cfg.command,
        args: Array.isArray(cfg.args) ? cfg.args.map(String) : [],
        env: cfg.env && typeof cfg.env === "object" ? cfg.env : {},
      });
    }
  }

  return {
    commands: [...commands.values()].map((c) => ({
      name: c.name,
      description: c.description || null,
      source: `pi-ext:${c.extName}`,
    })),
    tools: [...tools.keys()],
    toolGuidelines,
    mcpServers: stdioMcp,
    mcpHttpUrl,
    mcpToken: mcpHttpUrl ? mcpToken : null,
    warnings,
  };
}

async function handleBeforePrompt(prompt, cwd) {
  const ctx = makeContext(cwd);
  let currentPrompt = String(prompt ?? "");
  const injectedParts = [];

  // 1. Run `input` event hooks
  for (const { extName, handler } of handlers.get("input") || []) {
    try {
      const res = await handler({ text: currentPrompt, source: "interactive" }, ctx);
      if (res && res.action === "handled") {
        return { prompt: currentPrompt, injectedContext: null, handled: true };
      }
      if (res && res.action === "transform" && typeof res.text === "string") {
        currentPrompt = res.text;
      }
    } catch (err) {
      emit({
        type: "ui_notify",
        level: "warning",
        message: `[pi-compat:${extName}] input hook failed: ${err?.message || err}`,
      });
    }
  }

  // 2. Run `before_agent_start` event hooks
  for (const { extName, handler } of handlers.get("before_agent_start") || []) {
    try {
      const res = await handler({ prompt: currentPrompt, systemPrompt: "" }, ctx);
      if (res && typeof res === "object") {
        if (res.message && typeof res.message.content === "string" && res.message.content.trim()) {
          injectedParts.push(res.message.content.trim());
        }
        if (typeof res.systemPrompt === "string" && res.systemPrompt.trim()) {
          injectedParts.push(res.systemPrompt.trim());
        }
      }
    } catch (err) {
      emit({
        type: "ui_notify",
        level: "warning",
        message: `[pi-compat:${extName}] before_agent_start hook failed: ${err?.message || err}`,
      });
    }
  }

  return {
    prompt: currentPrompt,
    injectedContext: injectedParts.length > 0 ? injectedParts.join("\n\n") : null,
    handled: false,
  };
}

async function handleRunCommand(name, args, cwd) {
  const cmd = commands.get(name);
  if (!cmd) {
    return { ok: false, error: `unknown bridged command: ${name}` };
  }
  const ctx = makeContext(cwd);
  try {
    await cmd.handler(String(args ?? ""), ctx);
    return { ok: true, error: null };
  } catch (err) {
    return { ok: false, error: err?.message || String(err) };
  }
}

async function handleNotifyEvent(eventName, payload, cwd) {
  const ctx = makeContext(cwd);
  for (const { handler } of handlers.get(eventName) || []) {
    try {
      await handler(payload || {}, ctx);
    } catch {
      // Observational lifecycle hooks must never crash the session.
    }
  }
  return { ok: true };
}

// --- Main JSONL command loop ---
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });

rl.on("line", async (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let msg;
  try {
    msg = JSON.parse(trimmed);
  } catch {
    return;
  }

  if (msg.type === "ui_dialog_response") {
    const resolver = pendingDialogs.get(msg.id);
    if (resolver) {
      pendingDialogs.delete(msg.id);
      resolver(msg.response);
    }
    return;
  }

  const id = msg.id;
  try {
    let data = {};
    switch (msg.type) {
      case "init":
        data = await loadExtensions(msg.extensions || []);
        break;
      case "before_prompt":
        data = await handleBeforePrompt(msg.prompt, msg.cwd);
        break;
      case "run_command":
        data = await handleRunCommand(msg.name, msg.args, msg.cwd);
        break;
      case "notify_event":
        data = await handleNotifyEvent(msg.event, msg.payload, msg.cwd);
        break;
      case "shutdown":
        await handleNotifyEvent("session_shutdown", {}, INITIAL_CWD);
        if (mcpServer) mcpServer.close();
        emit({ type: "response", id, ok: true, data: {} });
        process.exit(0);
      default:
        throw new Error(`unknown bridge command: ${msg.type}`);
    }
    emit({ type: "response", id, ok: true, data });
  } catch (err) {
    emit({
      type: "response",
      id,
      ok: false,
      error: err?.message || String(err),
    });
  }
});

rl.on("close", () => {
  if (mcpServer) mcpServer.close();
  process.exit(0);
});
