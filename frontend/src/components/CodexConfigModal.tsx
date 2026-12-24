import { useState } from 'react';
import { Check, Copy, Terminal, X } from 'lucide-react';

interface CodexConfigModalProps {
  open: boolean;
  onClose: () => void;
  apiBaseUrl?: string;
  keyHint?: string;
}

export function CodexConfigModal({
  open,
  onClose,
  apiBaseUrl = typeof window !== 'undefined' ? `${window.location.origin}/v1` : 'https://api.example.com/v1',
  keyHint = 'sk-your-apicloud-key',
}: CodexConfigModalProps) {
  const [copiedKey, setCopiedKey] = useState<string | null>(null);

  if (!open) return null;

  const codexToml = `model_provider = "apicloud"
model = "gpt-6.3-astra"
model_reasoning_effort = "high"

[model_providers.apicloud]
name = "APICloud"
base_url = "${apiBaseUrl}"
wire_api = "responses"
env_key = "APICLOUD_API_KEY"`;

  const shellExport = `export APICLOUD_API_KEY="${keyHint}"

# 1. Codex CLI（官方推荐）
codex

# 2. OpenAI Official Python SDK
python3 - << 'EOF'
from openai import OpenAI

client = OpenAI(
    base_url="${apiBaseUrl}",
    api_key="${keyHint}",
)
resp = client.responses.create(
    model="gpt-6.3-astra",
    input="Hello from APICloud!",
)
print(resp.output_text)
EOF`;

  const copyText = async (id: string, text: string) => {
    try {
      await navigator.clipboard.writeText(text);
      setCopiedKey(id);
      setTimeout(() => setCopiedKey(null), 1800);
    } catch {
      // ignore clipboard errors
    }
  };

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label="Codex CLI / OpenAI SDK 接入指引"
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4"
      onClick={onClose}
    >
      <div
        className="g-card w-full max-w-2xl p-6 pb-7 flex flex-col gap-4 max-h-[88vh] overflow-y-auto"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-2">
            <Terminal className="w-5 h-5 text-[var(--brand-primary)]" />
            <h2 className="text-[17px] font-semibold">Codex CLI / OpenAI SDK 接入指引</h2>
          </div>
          <button
            type="button"
            aria-label="关闭"
            onClick={onClose}
            className="p-1.5 rounded-full hover:bg-[var(--bg-surface-alt)] cursor-pointer"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        <p className="text-[13px] text-[var(--text-secondary)]">
          推荐使用独立环境变量 <code className="font-mono-num px-1.5 py-0.5 rounded bg-[var(--bg-surface-alt)]">APICLOUD_API_KEY</code>，
          不会覆盖本机原有的 OpenAI 或其他服务商凭证。
        </p>

        <div className="flex flex-col gap-2">
          <div className="flex items-center justify-between text-[12px] font-medium text-[var(--text-secondary)]">
            <span>~/.codex/config.toml</span>
            <button
              type="button"
              onClick={() => copyText('toml', codexToml)}
              className="g-btn-outline px-2.5 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer"
            >
              {copiedKey === 'toml' ? <Check className="w-3.5 h-3.5 text-[var(--sem-green)]" /> : <Copy className="w-3.5 h-3.5" />}
              {copiedKey === 'toml' ? '已复制' : '复制配置'}
            </button>
          </div>
          <pre className="p-3.5 rounded-xl bg-[var(--bg-surface-alt)] font-mono-num text-[12px] overflow-x-auto border border-[var(--border-hairline)]">
            {codexToml}
          </pre>
        </div>

        <div className="flex flex-col gap-2">
          <div className="flex items-center justify-between text-[12px] font-medium text-[var(--text-secondary)]">
            <span>Shell 环境变量与快速验证</span>
            <button
              type="button"
              onClick={() => copyText('shell', shellExport)}
              className="g-btn-outline px-2.5 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer"
            >
              {copiedKey === 'shell' ? <Check className="w-3.5 h-3.5 text-[var(--sem-green)]" /> : <Copy className="w-3.5 h-3.5" />}
              {copiedKey === 'shell' ? '已复制' : '复制命令'}
            </button>
          </div>
          <pre className="p-3.5 rounded-xl bg-[var(--bg-surface-alt)] font-mono-num text-[12px] overflow-x-auto border border-[var(--border-hairline)]">
            {shellExport}
          </pre>
        </div>
      </div>
    </div>
  );
}
