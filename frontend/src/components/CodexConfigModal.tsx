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
  keyHint,
}: CodexConfigModalProps) {
  const [copiedKey, setCopiedKey] = useState<string | null>(null);

  if (!open) return null;

  const hasConcreteKey = Boolean(keyHint && keyHint.trim() && keyHint !== 'sk-your-apicloud-key');
  const effectiveKey = hasConcreteKey ? keyHint!.trim() : 'sk-your-apicloud-key';
  const origin = apiBaseUrl.replace(/\/v1\/?$/, '');

  const codexToml = `model_provider = "OpenAI"
model = "gpt-6.3-astra"
model_reasoning_effort = "high"

[model_providers.OpenAI]
name = "APICloud"
base_url = "${apiBaseUrl}"
wire_api = "responses"
experimental_bearer_token = "${effectiveKey}"`;

  const setupScriptUrl = `${origin}/codex-apicloud-setup.sh`;
  const oneClickScriptCmd = hasConcreteKey
    ? `APICLOUD_API_KEY="${effectiveKey}" bash <(curl --noproxy '*' -fsSL ${setupScriptUrl})`
    : `bash <(curl --noproxy '*' -fsSL ${setupScriptUrl})`;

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
      aria-label="Codex CLI 接入指引"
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
            <h2 className="text-[17px] font-semibold">Codex CLI 接入指引</h2>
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
          {hasConcreteKey
            ? '已自动将新生成的 API Key 填充至以下配置中，可直接复制写入本地配置或运行一键配置脚本。'
            : '可将下方配置写入本地 ~/.codex/config.toml，或直接运行一键配置脚本交互式选择模型与备份恢复。'}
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
            <span>一键配置脚本（macOS / Linux）</span>
            <button
              type="button"
              onClick={() => copyText('script', oneClickScriptCmd)}
              className="g-btn-outline px-2.5 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer"
            >
              {copiedKey === 'script' ? <Check className="w-3.5 h-3.5 text-[var(--sem-green)]" /> : <Copy className="w-3.5 h-3.5" />}
              {copiedKey === 'script' ? '已复制' : '复制命令'}
            </button>
          </div>
          <pre className="p-3.5 rounded-xl bg-[var(--bg-surface-alt)] font-mono-num text-[12px] overflow-x-auto border border-[var(--border-hairline)] whitespace-pre-wrap break-all">
            {oneClickScriptCmd}
          </pre>
          <p className="text-[12px] text-[var(--text-tertiary)]">
            运行后按菜单交互操作：1–7 切换 APICloud 模型（默认 gpt-6.3-astra），8 一键恢复原始配置备份，写入后自动检测连通性。
          </p>
        </div>
      </div>
    </div>
  );
}
