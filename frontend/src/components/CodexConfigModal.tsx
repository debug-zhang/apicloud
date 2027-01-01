import { useEffect, useRef, useState } from 'react';
import { AlertCircle, Check, Copy, Terminal } from 'lucide-react';
import { copyToClipboard } from '../utils/format';
import { ModalDialog } from './ModalDialog';
import { useToast } from './ToastProvider';

export const CODEX_MODEL_PRESETS = [
  'gpt-6.3-astra',
  'gpt-6.2-astra',
  'gpt-6.2-sol',
  'gpt-6.1-sol',
  'gpt-6-luna',
  'gpt-5.4',
  'gpt-5.3-codex-spark',
] as const;

export function escapeTomlBasicString(val: string): string {
  let out = '';
  for (let i = 0; i < val.length; i += 1) {
    const ch = val[i];
    const code = ch.charCodeAt(0);
    if (ch === '\\') out += '\\\\';
    else if (ch === '"') out += '\\"';
    else if (ch === '\t') out += '\\t';
    else if (ch === '\b') out += '\\b';
    else if (ch === '\f') out += '\\f';
    else if (ch === '\r' || ch === '\n') continue;
    else if (code < 0x20 || code === 0x7f) {
      out += `\\u${code.toString(16).padStart(4, '0')}`;
    } else {
      out += ch;
    }
  }
  return out;
}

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
  const toast = useToast();
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const [selectedModel, setSelectedModel] = useState<string>(CODEX_MODEL_PRESETS[0]);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    if (!open) {
      setCopiedKey(null);
      if (timerRef.current) {
        clearTimeout(timerRef.current);
        timerRef.current = null;
      }
    }
  }, [open]);

  useEffect(() => {
    return () => {
      if (timerRef.current) clearTimeout(timerRef.current);
    };
  }, []);

  if (!open) return null;

  const cleanBaseUrl = apiBaseUrl.trim().replace(/\/+$/, '');
  const hasConcreteKey = Boolean(keyHint && keyHint.trim() && keyHint !== 'sk-your-apicloud-key');
  const effectiveKey = hasConcreteKey ? keyHint!.trim() : 'sk-your-apicloud-key';
  const schemeEnd = cleanBaseUrl.indexOf('://');
  let origin = cleanBaseUrl;
  if (schemeEnd >= 0) {
    const pathStart = cleanBaseUrl.indexOf('/', schemeEnd + 3);
    if (pathStart >= 0) {
      const authority = cleanBaseUrl.slice(0, pathStart);
      const path = cleanBaseUrl.slice(pathStart).replace(/(?:\/+v1)+$/i, '').replace(/\/+$/, '');
      origin = `${authority}${path}`;
    }
  } else {
    origin = cleanBaseUrl.replace(/(?:\/+v1)+$/i, '').replace(/\/+$/, '');
  }

  const codexToml = `model_provider = "OpenAI"
model = "${escapeTomlBasicString(selectedModel)}"
model_reasoning_effort = "high"

[model_providers.OpenAI]
base_url = "${escapeTomlBasicString(origin)}/v1"
experimental_bearer_token = "${escapeTomlBasicString(effectiveKey)}"
model_catalog_url = "${escapeTomlBasicString(origin)}/backend-api/codex/models"
name = "OpenAI"
requires_openai_auth = false
supports_websockets = true
websocket_connect_timeout_ms = 5000
wire_api = "responses"`;

  const setupScriptUrl = `${origin}/codex-apicloud-setup.sh`;
  const shellQuotedUrl = setupScriptUrl.replace(/'/g, `'\\''`);
  // Never inline plaintext API key in shell command so it stays out of ~/.zsh_history,
  // and preserve user environment proxy settings instead of forcing --noproxy '*' (R2-086).
  const oneClickScriptCmd = `bash <(curl -fsSL '${shellQuotedUrl}')`;

  const copyText = async (id: string, text: string) => {
    const ok = await copyToClipboard(text);
    if (!ok) {
      toast.error(new Error('无法访问剪贴板，请手动选中上方内容复制'));
      return;
    }
    setCopiedKey(id);
    if (timerRef.current) clearTimeout(timerRef.current);
    timerRef.current = setTimeout(() => setCopiedKey(null), 1800);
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
      {hasConcreteKey ? (
        <p className="text-[13px] text-[var(--text-secondary)]">
          已自动将您的 API Key 填充至下方配置文件，可直接复制写入本地；或运行一键配置脚本按提示隐藏粘贴密钥（不会写入 shell 历史）。
        </p>
      ) : (
        <div className="rounded-xl border border-[var(--sem-red)]/30 bg-[var(--sem-red-bg)] px-3.5 py-2.5 flex items-start gap-2 text-[12px] text-[var(--sem-red)]">
          <AlertCircle className="w-4 h-4 shrink-0 mt-0.5" />
          <span>
            当前未指定具体 API Key。请将下方占位符 <code className="font-mono-num font-semibold">sk-your-apicloud-key</code> 替换为您在「我的 API Key」中查看/复制的真实密钥（历史旧 Key 无法找回明文，可新建替代），直接复制占位符会触发 401 鉴权失败。
          </span>
        </div>
      )}

      <div className="flex flex-col gap-2">
        <div className="flex flex-wrap items-center justify-between gap-2 text-[12px] font-medium text-[var(--text-secondary)]">
          <span>~/.codex/config.toml</span>
          <div className="flex items-center gap-2">
            <select
              aria-label="选择默认模型"
              value={selectedModel}
              onChange={(e) => setSelectedModel(e.target.value)}
              className="g-input py-1 px-2 text-[12px] font-mono-num"
            >
              {CODEX_MODEL_PRESETS.map((m) => (
                <option key={m} value={m}>
                  {m}
                </option>
              ))}
            </select>
            <button
              type="button"
              onClick={() => void copyText('toml', codexToml)}
              className="g-btn-outline px-2.5 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer"
            >
              {copiedKey === 'toml' ? <Check className="w-3.5 h-3.5 text-[var(--sem-green)]" /> : <Copy className="w-3.5 h-3.5" />}
              {copiedKey === 'toml' ? '已复制' : '复制配置'}
            </button>
          </div>
        </div>
        <pre className="p-3.5 rounded-xl bg-[var(--bg-surface-alt)] font-mono-num text-[12px] whitespace-pre-wrap break-all border border-[var(--border-hairline)]">
          {codexToml}
        </pre>
        <p className="text-[12px] text-[var(--text-tertiary)]">
          若本地旧配置中存在顶层 <code className="font-mono-num">model_catalog_json</code>（指向静态 <code className="font-mono-num">models.json</code>），请删除该行，否则静态模型表会覆盖网关实时目录，导致新模型在界面显示为 Custom。
        </p>
      </div>

      <div className="flex flex-col gap-2">
        <div className="flex items-center justify-between text-[12px] font-medium text-[var(--text-secondary)]">
          <span>一键配置脚本（macOS / Linux）</span>
          <button
            type="button"
            onClick={() => void copyText('script', oneClickScriptCmd)}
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
          支持无损合并现有 ~/.codex/config.toml（保留 MCP、profiles 等其他配置，并自动清理冲突的旧 model_catalog_json），交互隐藏输入密钥不留命令历史：1–7 切换模型，8 无损移除 APICloud 配置并保留其余用户配置，9 只读检测网络延迟与当前配置。
        </p>
      </div>
    </ModalDialog>
  );
}
