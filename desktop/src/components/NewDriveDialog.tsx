import * as Collapsible from "@radix-ui/react-collapsible";
import { AlertCircle, ChevronRight } from "lucide-react";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { errorInfo } from "../lib/api";
import { defaultLetter } from "../lib/drives";
import { errorAction, errorTitle, sentence } from "../lib/errors";
import { idProblem, parseSourceInput, revisionProblem, SOURCE_TYPES, subfolderProblem } from "../lib/source";
import type { AccountStatus, ErrorInfo, MountInfo, MountSpec, Profile, SourceType } from "../lib/types";
import { Select } from "./common";
import { SignInForm } from "./SignInForm";
import { Dialog } from "./ui/overlay";
import { Button, cn, Field, Input, Kbd, Label, Segmented, Switch } from "./ui/primitives";

export interface NewDriveInitial {
  source_type?: SourceType;
  id?: string;
}

export interface MountRequest {
  spec: MountSpec;
  save: boolean;
  autoMount: boolean;
}

const LOOKS_LIKE_SOURCE = /^(?:(?:https?:\/\/)?(?:www\.)?huggingface\.co\/|hf:\/\/|(?:datasets|spaces|buckets|models)\/)/i;

const PLACEHOLDER: Record<SourceType, string> = {
  model: "openai-community/gpt2",
  dataset: "HuggingFaceFW/fineweb-edu",
  space: "gradio/hello_world",
  bucket: "your-name/bucket-name",
};

export { defaultLetter } from "../lib/drives";

interface NewDriveProps {
  open: boolean;
  onOpenChange: (o: boolean) => void;
  initial?: NewDriveInitial;
  freeLetters: string[];
  profiles: Profile[];
  account: AccountStatus | null;
  driverInstalled: boolean;
  onSubmit: (req: MountRequest) => Promise<MountInfo>;
  onSignIn: (account: AccountStatus) => void;
  onInstallDriver: () => void;
  onRefresh?: () => void;
  notice?: ReactNode;
  loading?: boolean;
  reconnectOnStart?: boolean;
}

export function NewDriveDialog(props: NewDriveProps) {
  return props.open ? <DriveForm {...props} /> : null;
}

function DriveForm({
  onOpenChange, initial, freeLetters, profiles, account, driverInstalled,
  onSubmit, onSignIn, onInstallDriver, onRefresh, notice, loading, reconnectOnStart,
}: NewDriveProps) {
  const [type, setType] = useState<SourceType>(initial?.source_type ?? "model");
  const [idText, setIdText] = useState(initial?.id ?? "");
  const [revision, setRevision] = useState("");
  const [subfolder, setSubfolder] = useState("");
  const suggestion = loading ? "" : defaultLetter(freeLetters, profiles);
  const [target, setTarget] = useState(suggestion);
  // Fill an initially empty draft once; polling must not change its destination.
  if (!target && suggestion) setTarget(suggestion);
  const available = !!target && freeLetters.includes(target);
  const [signIn, setSignIn] = useState(false);
  const [signingIn, setSigningIn] = useState(false);
  const [writable, setWritable] = useState(true);
  const [save, setSave] = useState(true);
  const [autoMount, setAutoMount] = useState(false);
  const [advanced, setAdvanced] = useState(false);
  const [touched, setTouched] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<ErrorInfo | null>(null);
  const idRef = useRef<HTMLInputElement>(null);
  const letterRef = useRef<HTMLDivElement>(null);
  const errorRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (error && errorAction(error) === "pick_letter") letterRef.current?.querySelector("select")?.focus();
    else if (error) errorRef.current?.focus();
  }, [error]);

  /**
   * Pasted Hub URLs and prefixed ids (`datasets/…`, `hf://buckets/…`) fill in
   * the type, revision and folder. Applied on paste and when the field loses
   * focus, never while typing, so typing a URL by hand is not mangled.
   */
  const applySourceText = (text: string): string => {
    if (!LOOKS_LIKE_SOURCE.test(text.trim())) return text;
    const p = parseSourceInput(text);
    setType(p.source_type ?? "model");
    setIdText(p.id);
    setRevision(p.revision ?? "");
    setSubfolder(p.subfolder ?? "");
    setAdvanced(!!(p.revision || p.subfolder));
    setError(null);
    return p.id;
  };

  const id = idText.trim();
  const isBucket = type === "bucket";
  const problems = {
    id: idProblem(type, id),
    revision: isBucket ? null : revisionProblem(revision),
    subfolder: subfolderProblem(subfolder),
  };
  const invalid = Object.values(problems).some(Boolean);

  const reservedBy = useMemo(() => {
    const map = new Map<string, string>();
    for (const p of profiles) map.set(p.spec.target, p.name);
    return map;
  }, [profiles]);

  const letterOptions: { value: string; label: string; disabled?: boolean }[] = freeLetters.map((l) => ({
    value: l,
    label: reservedBy.has(l) ? `${l}  — saved for ${reservedBy.get(l)}` : l,
  }));

  if (target && !available) letterOptions.unshift({ value: target, label: `${target} in use`, disabled: true });
  const signedIn = account?.state === "signed_in" || account?.state === "stored" || (account?.state === "unverified" && !!account.stored_account);

  const submit = async () => {
    if (submitting || !driverInstalled || loading || !available) return;
    setTouched(true);
    if (LOOKS_LIKE_SOURCE.test(id)) {
      // A URL typed by hand and submitted with Enter: split it first and let
      // the person review the filled-in fields.
      try {
        applySourceText(idText);
      } catch (e) {
        setError(errorInfo(e));
      }
      return;
    }
    if (invalid) {
      if (problems.id) idRef.current?.focus();
      else if (problems.revision || problems.subfolder) setAdvanced(true);
      return;
    }
    const spec: MountSpec = {
      source_type: type,
      id,
      subfolder: subfolder.trim().replace(/^\/+|\/+$/g, "") || null,
      revision: isBucket ? null : revision.trim() || null,
      target,
      read_only: !isBucket || !writable,
    };
    setSubmitting(true);
    setError(null);
    try {
      await onSubmit({ spec, save, autoMount: save && autoMount });
      onOpenChange(false);
    } catch (e) {
      const info = errorInfo(e);
      setError(info);
    } finally {
      setSubmitting(false);
    }
  };

  const action = error ? errorAction(error) : "none";

  if (signIn) {
    return (
      <Dialog
        open
        title="Drive access"
        description={signedIn ? "Signing in replaces your saved token. Your drive settings stay here." : "Your drive settings stay here while you sign in."}
        onOpenChange={(open) => { if (!open && !signingIn) setSignIn(false); }}
        closeDisabled={signingIn}
      >
        <div className="pb-4">
          <SignInForm
            onBusyChange={setSigningIn}
            onCancel={() => setSignIn(false)}
            onSignedIn={(next) => {
              onSignIn(next);
              setSignIn(false);
              setError(null);
            }}
          />
        </div>
      </Dialog>
    );
  }

  return (
    <Dialog
      open
      onOpenChange={(o) => !submitting && onOpenChange(o)}
      closeDisabled={submitting}
      title="New drive"
      description="Paste a Hugging Face link or enter a source ID."
      width={560}
      footer={
        <>
          <span className="mr-auto min-w-0 text-[12px] text-fg-3" role="status">
            {submitting ? `Connecting to ${target}…` : loading ? "Checking drives…" : driverInstalled && available && <><Kbd>Enter</Kbd> to mount</>}
          </span>
          <Button variant="ghost" onClick={() => onOpenChange(false)} disabled={submitting}>
            Cancel
          </Button>
          <Button type="submit" form="new-drive-form" variant="primary" loading={submitting} disabled={!driverInstalled || !available || loading}>
            {submitting ? "Mounting…" : action === "retry" ? `Retry on ${target}` : `Mount as ${target || "drive"}`}
          </Button>
        </>
      }
    >
      <form
        id="new-drive-form"
        aria-busy={submitting}
        onSubmit={(e) => {
          e.preventDefault();
          void submit();
        }}
      >
        <fieldset disabled={submitting} className="flex min-w-0 flex-col gap-4 pb-2 short-window:gap-2.5 short-window:pb-0">
          {notice}
          {!driverInstalled && !notice && (
            <ErrorBox
              info={{ code: "driver_missing", message: "WinFsp is needed to create drives", hint: null }}
              actionLabel="Install WinFsp"
              onAction={onInstallDriver}
            />
          )}
          {error && !(action === "install_driver" && !driverInstalled) && !(action === "pick_letter" && !available) && (
            <div ref={errorRef} tabIndex={-1}>
              <ErrorBox
                info={error}
                actionLabel={action === "sign_in" ? (signedIn ? "Change token" : "Sign in") : action === "install_driver" ? "Install WinFsp" : undefined}
                onAction={action === "sign_in" ? () => setSignIn(true) : action === "install_driver" ? () => { setError(null); onInstallDriver(); } : undefined}
              />
            </div>
          )}
          <div className="flex flex-col gap-1.5 short-window:flex-row short-window:items-center short-window:gap-4">
            <Label>Type</Label>
            <Segmented
              label="Source type"
              value={type}
              onChange={(t) => {
                setType(t);
                setError(null);
              }}
              options={SOURCE_TYPES.map((t) => ({ value: t.value, label: t.label }))}
            />
          </div>

          <Field
            label={isBucket ? "Bucket" : "Repository"}
            htmlFor="nd-id"
            error={touched ? problems.id : null}
            hint={!error && (signedIn
              ? account?.state === "signed_in" && account.account?.name ? `Signed in as ${account.account.name}` : "Stored access has not been verified."
              : <>
                  {isBucket ? "Buckets need a token with access." : "Public repositories need no account."}{" "}
                  <button type="button" className="font-medium text-fg underline underline-offset-2" onClick={() => setSignIn(true)}>
                    Sign in
                  </button>
                  {!isBucket && " for private or gated access."}
                </>)}
          >
            <Input
              id="nd-id"
              ref={idRef}
              mono
              autoFocus
              value={idText}
              placeholder={PLACEHOLDER[type]}
              invalid={touched && !!problems.id}
              onChange={(e) => {
                setIdText(e.target.value);
                setError(null);
              }}
              onPaste={(e) => {
                const pasted = e.clipboardData.getData("text");
                const input = e.currentTarget;
                const next = input.value.slice(0, input.selectionStart ?? 0) + pasted + input.value.slice(input.selectionEnd ?? 0);
                if (applySourceText(next) !== next) e.preventDefault();
              }}
              onBlur={() => applySourceText(idText)}
              disabled={submitting}
            />
          </Field>

          <div className="grid grid-cols-[140px_1fr] items-start gap-4 max-[520px]:grid-cols-1">
            <div ref={letterRef} className="flex flex-col gap-1.5">
              <Label htmlFor="nd-letter">Drive letter</Label>
              <Select
                id="nd-letter"
                value={target}
                onChange={(v) => {
                  setTarget(v);
                  if (error && errorAction(error) === "pick_letter") setError(null);
                }}
                disabled={loading || freeLetters.length === 0 || submitting}
                options={loading && !target
                  ? [{ value: "", label: "Checking…", disabled: true }]
                  : letterOptions.length ? letterOptions : [{ value: "", label: "None free", disabled: true }]}
              />
            </div>
            <div className="pt-6 text-[12.5px] leading-relaxed text-fg-3 max-[520px]:pt-0">
              {isBucket
                ? writable
                  ? "Closing a file saves it locally. Uploads continue in the background. Unmounting waits for them."
                  : "The bucket is mounted read-only."
                : "Read-only. Files are cached on this PC as you open them."}
            </div>
          </div>

          {!available && !loading && !submitting && driverInstalled && (
            <p role="alert" className="text-[13px] text-danger">
              {freeLetters.length ? `${target} is now in use. Choose another letter.` : "No drive letter is free. Disconnect an unused drive."}{" "}
              {onRefresh && <button type="button" className="font-medium underline underline-offset-2" onClick={onRefresh}>Check again</button>}
            </p>
          )}

          {isBucket && (
            <div className="-my-2">
              <Switch
                checked={writable}
                onCheckedChange={setWritable}
                label="Allow changes"
                description="Create, edit, rename and delete files in the bucket."
                disabled={submitting}
              />
            </div>
          )}

          <Collapsible.Root open={advanced} onOpenChange={setAdvanced}>
            <Collapsible.Trigger asChild>
              <button
                type="button"
                className="-ml-1 inline-flex items-center gap-1 rounded-[8px] px-1 py-0.5 text-[13px] font-medium text-fg-2 hover:text-fg"
              >
                <ChevronRight className={cn("size-4 transition-transform duration-150", advanced && "rotate-90")} aria-hidden />
                {isBucket ? "Folder" : "Revision and folder"}
              </button>
            </Collapsible.Trigger>
            <Collapsible.Content className="anim-fade">
              <div className={cn("mt-3 grid gap-4", isBucket ? "grid-cols-1" : "grid-cols-2 max-[520px]:grid-cols-1")}>
                {!isBucket && (
                  <Field label="Revision" htmlFor="nd-rev" error={problems.revision} hint="Branch, tag or commit. Default: main.">
                    <Input
                      id="nd-rev"
                      mono
                      value={revision}
                      placeholder="main"
                      invalid={!!problems.revision}
                      onChange={(e) => setRevision(e.target.value)}
                      disabled={submitting}
                    />
                  </Field>
                )}
                <Field label="Folder" htmlFor="nd-sub" error={problems.subfolder} hint="Mount only this folder.">
                  <Input
                    id="nd-sub"
                    mono
                    value={subfolder}
                    placeholder="e.g. onnx"
                    invalid={!!problems.subfolder}
                    onChange={(e) => setSubfolder(e.target.value)}
                    disabled={submitting}
                  />
                </Field>
              </div>
            </Collapsible.Content>
          </Collapsible.Root>

          <div className="divide-y divide-border rounded-[14px] border border-border px-4 short-window:grid short-window:grid-cols-2 short-window:divide-x short-window:divide-y-0 short-window:px-0 short-window:*:gap-3 short-window:*:px-3 short-window:*:py-2">
            <Switch
              checked={save}
              onCheckedChange={setSave}
              label="Save to my drives"
              description="Reuse these settings."
              disabled={submitting}
            />
            <Switch
              checked={save && autoMount}
              onCheckedChange={setAutoMount}
              label="Mount when hf-mount starts"
              description={save && autoMount && reconnectOnStart === false ? "Also enable “Mount saved drives” in Settings." : undefined}
              disabled={!save || submitting}
            />
          </div>
          <button type="submit" hidden aria-hidden tabIndex={-1} />
        </fieldset>
      </form>
    </Dialog>
  );
}

function ErrorBox({ info, actionLabel, onAction }: { info: ErrorInfo; actionLabel?: string; onAction?: () => void }) {
  return (
    <div role="alert" className="anim-fade flex flex-wrap items-start gap-3 rounded-[14px] bg-danger-soft px-4 py-3">
      <AlertCircle className="mt-0.5 size-4 shrink-0 text-danger" aria-hidden />
      <div className="min-w-[200px] flex-1 text-[13px]">
        <p className="font-medium text-fg">{errorTitle(info)}</p>
        <p className="selectable text-fg-2">{sentence(info.message)}</p>
        {info.hint && <p className="mt-0.5 text-fg-3">{sentence(info.hint)}</p>}
      </div>
      {actionLabel && onAction && (
        <Button size="sm" onClick={onAction} className="self-center">
          {actionLabel}
        </Button>
      )}
    </div>
  );
}
