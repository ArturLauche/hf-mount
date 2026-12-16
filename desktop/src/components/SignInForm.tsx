import { Eye, EyeOff, ExternalLink, KeyRound } from "lucide-react";
import { useState } from "react";
import { useGuard } from "../hooks/useGuard";
import { api, errorInfo } from "../lib/api";
import { errorTitle, sentence } from "../lib/errors";
import { HF_TOKENS_URL, openUrl } from "../lib/native";
import type { AccountStatus, ErrorInfo } from "../lib/types";
import { Button, Field, Input } from "./ui/primitives";

export function SignInForm({ onSignedIn, onCancel, onBusyChange }: {
  onSignedIn: (a: AccountStatus) => void;
  onCancel?: () => void;
  onBusyChange?: (busy: boolean) => void;
}) {
  const [token, setToken] = useState("");
  const [visible, setVisible] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<ErrorInfo | null>(null);
  const guard = useGuard();

  const looksWrong = token.trim().length > 0 && !/^hf_[A-Za-z0-9]{20,}$/.test(token.trim());

  const submit = async () => {
    if (!token.trim() || busy) return;
    setBusy(true);
    onBusyChange?.(true);
    setError(null);
    try {
      const status = await api.signIn(token.trim());
      setToken("");
      onSignedIn(status);
    } catch (e) {
      setError(errorInfo(e));
    } finally {
      setBusy(false);
      onBusyChange?.(false);
    }
  };

  return (
    <>
      <div className="flex items-start gap-3">
        <div className="grid size-9 shrink-0 place-items-center rounded-[11px] border border-border bg-surface-2">
          <KeyRound className="size-4 text-fg-2" aria-hidden />
        </div>
        <div>
          <h2 className="text-[15px] font-semibold text-fg">Sign in with an access token</h2>
          <p className="mt-0.5 text-[13px] text-fg-2">
            Use a token with read access for repositories or write access to change buckets. Windows Credential Manager stores it after verification.
          </p>
        </div>
      </div>
      <form
        className="mt-5 flex flex-col gap-4"
        onSubmit={(e) => {
          e.preventDefault();
          void submit();
        }}
      >
        <Field
          label="Access token"
          htmlFor="token"
          error={error ? `${errorTitle(error)}: ${sentence(error.message)}` : null}
          hint={looksWrong ? "Hugging Face tokens start with hf_." : "The token is checked with Hugging Face before it is saved."}
        >
          <div className="relative">
            <Input
              id="token"
              mono
              type={visible ? "text" : "password"}
              value={token}
              onChange={(e) => {
                setToken(e.target.value);
                setError(null);
              }}
              placeholder="hf_…"
              invalid={!!error}
              className="pr-11"
              autoFocus={!!onCancel}
              disabled={busy}
            />
            <button
              type="button"
              onClick={() => setVisible((v) => !v)}
              aria-label={visible ? "Hide token" : "Show token"}
              aria-pressed={visible}
              className="absolute right-1.5 top-1/2 grid size-7 -translate-y-1/2 place-items-center rounded-[8px] text-fg-3 hover:bg-surface-2 hover:text-fg"
            >
              {visible ? <EyeOff className="size-4" /> : <Eye className="size-4" />}
            </button>
          </div>
        </Field>
        <div className="flex flex-wrap items-center gap-2">
          <Button type="submit" variant="primary" loading={busy} disabled={!token.trim()}>
            {busy ? "Checking…" : "Sign in"}
          </Button>
          {onCancel && (
            <Button variant="ghost" onClick={onCancel} disabled={busy}>
              Cancel
            </Button>
          )}
          <Button variant="ghost" className="ml-auto" icon={<ExternalLink className="size-3.5" />} onClick={() => guard(openUrl(HF_TOKENS_URL), "Could not open the browser")}>
            Create a token
          </Button>
        </div>
      </form>
    </>
  );
}
