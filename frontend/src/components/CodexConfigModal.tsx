import { useState } from 'react';
import { Check, Copy, Terminal } from 'lucide-react';
import { ModalDialog } from './ModalDialog';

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
base_url = "${apiBaseUrl}"
experimental_bearer_token = "${effectiveKey}"
model_catalog_url = "${apiBaseUrl}/models"
name = "OpenAI"
requires_openai_auth = false
wire_api = "responses"`;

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
    <ModalDialog
      open={open}
      onClose={onClose}
      ariaLabel="Codex CLI 接入指引"
      title="Codex CLI 接入指引"
      icon={<Terminal className="w-5 h-5 text-[var(--brand-primary)] shrink-0" />}
      maxWidth="max-w-3xl"
      footer={
        <button
          type="button"
          onClick={onClose}
          className="g-btn-outline px-4 py-1.5 text-[13px] cursor-pointer"
        >
          关闭
        </button>
      }
    >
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
        <pre className="p-3.5 rounded-xl bg-[var(--bg-surface-alt)] font-mono-num text-[12px] whitespace-pre-wrap break-all border border-[var(--border-hairline)]">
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
        <pre className="p-3.5 rounded-xl bg-[var(--bg-surface-alt)] font-mono-num text-[12px] whitespace-pre-wrap break-all border border-[var(--border-hairline)]">
          {oneClickScriptCmd}
        </pre>
        <p className="text-[12px] text-[var(--text-tertiary)]">
          运行后按菜单交互操作：1–7 切换 APICloud 模型（默认 gpt-6.3-astra），8 一键恢复原始配置备份，写入后自动检测连通性。
        </p>
      </div>
    </ModalDialog>
  );
}
