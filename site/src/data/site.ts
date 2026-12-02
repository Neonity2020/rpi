export interface Feature {
  title: string;
  body: string;
  tag: string;
}

export interface ContextTier {
  n: string;
  title: string;
  body: string;
}

export interface ToolInfo {
  name: string;
  desc: string;
  args: string;
}

export const features: Feature[] = [
  {
    title: 'Full-screen TUI & JSON-RPC',
    body: 'Ships a Ratatui terminal UI by default (Markdown rendering, persistent history, live context bar), plus streaming REPL, --output-format json, and a JSON-RPC 2.0 stdio server (--mode rpc) in one Rust binary.',
    tag: 'rust',
  },
  {
    title: 'Prompt Caching, retries & Ctrl+C',
    body: 'OpenAI, Anthropic (with automatic ephemeral Prompt Caching), Xiaomi MiMo, and DeepSeek over SSE with non-streaming fallback, 429/5xx retries, and instant Ctrl+C process-group reaping.',
    tag: 'resilience',
  },
  {
    title: 'Approval modes, /undo & max_steps',
    body: 'Run in auto, ask (high-risk re-confirmation), or read-only mode. Every write and edit renders an inline colored diff, pushes to a hash-checked /undo stack, and respects configurable max_steps.',
    tag: 'trust',
  },
  {
    title: 'Context governance',
    body: 'ASCII + CJK-aware token budgeting with three tiers — tool-output pruning, LLM compaction, and a hard-window guard — so long sessions never blow the context.',
    tag: 'tokens',
  },
  {
    title: 'Resumable JSONL transcripts',
    body: 'Every message, tool call, and compaction checkpoint is appended to JSONL sessions. Browse and jump across threads with /sessions, /resume, --session, or RPC session/history.',
    tag: 'jsonl',
  },
  {
    title: 'Project conventions & .gitignore',
    body: 'Automatically discovers AGENTS.md, .rpi/rules.md, .rpi/instructions.md, and CLAUDE.md from ~/.rpi/ and the git root down to cwd, while grep and find respect .gitignore rules.',
    tag: 'agents.md',
  },
];

export const tiers: ContextTier[] = [
  {
    n: 'Tier-1',
    title: 'Deterministic pruning',
    body: 'Oversized historical tool outputs are replaced with compact previews — keeping tool_use_id pairs intact and the most recent messages verbatim.',
  },
  {
    n: 'Tier-2',
    title: 'Conversation compaction',
    body: 'Earlier turns are condensed via an LLM summary at a safe user-turn boundary, anchored to the original user goal so root intent survives repeated compactions.',
  },
  {
    n: 'Tier-3',
    title: 'Hard-window guard',
    body: 'If the transcript still approaches 95% of the context window, the fewest oldest complete turns are dropped deterministically. Never a mid-tool dangling call.',
  },
];

export const tools: ToolInfo[] = [
  { name: 'read', desc: 'Read a text file with line numbers', args: 'path, offset, limit' },
  { name: 'write', desc: 'Create or overwrite a file (auto-creating parents)', args: 'path, content' },
  { name: 'edit', desc: 'Exact byte-for-byte string replacement', args: 'old_string, new_string' },
  { name: 'ls', desc: 'List directory entries, directories first', args: 'path, limit' },
  { name: 'grep', desc: 'Regex search over file contents (.gitignore-aware)', args: 'pattern, path, glob' },
  { name: 'find', desc: 'Wildcard search on file names (.gitignore-aware)', args: 'pattern, path, limit' },
  { name: 'bash', desc: 'Execute sh -c with timeout and process-group Ctrl+C kill', args: 'command, timeout_ms, cwd' },
];
