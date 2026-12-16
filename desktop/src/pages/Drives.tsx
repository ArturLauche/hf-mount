import { ArrowRight, Database, HardDrive, Box, Plus } from "lucide-react";
import { lazy, Suspense, useCallback, useMemo, useState } from "react";
import { Banner, PageHeader } from "../components/common";
import { DriveCard, type Busy, type DriveActions } from "../components/DriveCard";
import type { MountRequest, NewDriveInitial } from "../components/NewDriveDialog";
import { ConfirmDialog, useToast } from "../components/ui/overlay";
import { Button, Card, Kbd, Spinner } from "../components/ui/primitives";
import { api, errorInfo } from "../lib/api";
import { buildRows, defaultLetter, letterTaken, newProfileId, type DriveRow } from "../lib/drives";
import { errorTitle, sentence } from "../lib/errors";
import { copyText, openUrl, WINFSP_URL } from "../lib/native";
import { displayName, hubUrl } from "../lib/source";
import { useApp } from "../lib/state";
import type { MountInfo, Profile } from "../lib/types";
import { useGuard } from "../hooks/useGuard";
import { useUnmountReport } from "../hooks/useUnmountReport";
import { plural } from "../lib/format";

const NewDriveDialog = lazy(() => import("../components/NewDriveDialog").then((m) => ({ default: m.NewDriveDialog })));

const SUGGESTIONS = [
  { source_type: "model", id: "openai-community/gpt2" },
  { source_type: "dataset", id: "HuggingFaceFW/fineweb-edu" },
] as const;

export function DrivesPage({ draft, onNew, onClose }: {
  draft: NewDriveInitial | null;
  onNew: (initial?: NewDriveInitial) => void;
  onClose: () => void;
}) {
  const { overview, overviewError, profiles, profileStatus, refreshProfiles, setProfiles, refresh, account, setAccount, settings } = useApp();
  const toast = useToast();
  const guard = useGuard();
  const [busy, setBusy] = useState<Record<string, Busy>>({});
  const [forceAsk, setForceAsk] = useState<{ row: DriveRow; message: string } | null>(null);
  const [forgetAsk, setForgetAsk] = useState<DriveRow | null>(null);
  const [installing, setInstalling] = useState(false);
  const [installMessage, setInstallMessage] = useState<string | null>(null);

  const rows = useMemo(() => buildRows(overview?.mounts ?? [], profiles), [overview, profiles]);
  const free = overview?.free_letters ?? [];
  const loading = (!overview && !overviewError) || profileStatus === "loading";
  const firstDrive = !!overview && !overviewError && !overview.foreground_unavailable && profileStatus === "ready" && rows.length === 0;
  const driverInstalled = overview?.driver.installed;
  const bundled = overview?.driver.bundled_installer;

  const setRowBusy = (target: string, b: Busy) => setBusy((all) => ({ ...all, [target]: b }));

  const persistProfile = useCallback(
    async (p: Profile) => {
      try {
        setProfiles(await api.saveProfile(p));
        return true;
      } catch (e) {
        toast({ tone: "error", title: "Could not save the drive", body: errorInfo(e).message });
        return false;
      }
    },
    [setProfiles, toast],
  );

  const installDriver = useCallback(async () => {
    if (installing) return;
    setInstalling(true);
    setInstallMessage(null);
    try {
      if (!bundled) {
        await openUrl(WINFSP_URL);
        return;
      }
      await api.installDriver();
      await refresh();
      setInstallMessage("The installer finished. If WinFsp is still missing, Windows may need a restart.");
    } catch (e) {
      const info = errorInfo(e);
      if (driverInstalled) toast({ tone: "error", title: errorTitle(info), body: info.message });
      else setInstallMessage(sentence(info.message));
    } finally {
      setInstalling(false);
    }
  }, [bundled, driverInstalled, installing, refresh, toast]);

  const reportUnmount = useUnmountReport();

  const doMount = useCallback(
    async (req: MountRequest, existing?: DriveRow): Promise<MountInfo> => {
      const target = req.spec.target;
      setRowBusy(target, "mounting");
      try {
        const spec = await api.validateSpec(req.spec);
        if (existing?.mount?.state === "failed") {
          try {
            await api.dismissMount(target);
          } catch (e) {
            // An idle supervisor can exit before the failed row is retried.
            if (errorInfo(e).code !== "not_mounted") throw e;
          }
        }
        const mount = await api.startMount(spec, existing?.profile?.use_stored_token ?? true);
        const stamp = new Date().toISOString();
        if (existing?.profile) {
          // Only the time: the drive may have been edited while mounting.
          try {
            setProfiles(await api.markProfileMounted(existing.profile.id));
          } catch (e) {
            toast({ tone: "error", title: "Could not save the drive", body: errorInfo(e).message });
          }
        } else if (req.save) {
          await persistProfile({
            id: newProfileId(),
            name: displayName(spec),
            spec,
            auto_mount: req.autoMount,
            use_stored_token: true,
            created_at: stamp,
            last_mounted_at: stamp,
          });
        }
        toast({
          tone: "success",
          title: `Mounted at ${mount.spec.target}`,
          body: mount.resolved_source ?? undefined,
          action: { label: "Open in Explorer", onClick: () => guard(api.openDrive(mount.spec.target), "Could not open Explorer") },
        });
        return mount;
      } finally {
        setRowBusy(target, undefined);
        void refresh();
      }
    },
    [guard, persistProfile, refresh, setProfiles, toast],
  );

  const unmount = useCallback(
    async (row: DriveRow, force: boolean) => {
      setRowBusy(row.target, "unmounting");
      try {
        reportUnmount(await api.stopMount(row.target, force));
        setForceAsk(null);
      } catch (e) {
        const info = errorInfo(e);
        if (info.code === "busy_with_open_files" && !force) {
          setForceAsk({ row, message: sentence(info.message) });
        } else {
          setForceAsk(null);
          toast({ tone: "error", title: `Could not unmount ${row.target}`, body: sentence(info.message) });
        }
      } finally {
        setRowBusy(row.target, undefined);
        void refresh();
      }
    },
    [refresh, reportUnmount, toast],
  );

  const actions = useMemo<DriveActions>(() => ({
    open: (row) => guard(api.openDrive(row.target), "Could not open Explorer"),
    mount: (row) => {
      const go = async () => {
        try {
          await doMount({ spec: row.spec, save: false, autoMount: false }, row);
        } catch (e) {
          const info = errorInfo(e);
          toast({ tone: "error", title: `${row.target}: ${errorTitle(info)}`, body: sentence(info.message) });
        }
      };
      void go();
    },
    unmount: (row) => void unmount(row, false),
    dismiss: (row) => guard(api.dismissMount(row.target).finally(() => void refresh()), "Could not dismiss"),
    retryUploads: (row) =>
      void api
        .retryUploads(row.target)
        .then(() => toast({ tone: "info", title: `Retrying uploads on ${row.target}` }))
        .catch((e) => toast({ tone: "error", title: "Could not retry uploads", body: errorInfo(e).message })),
    copyPath: (row) =>
      guard(
        copyText(`${row.target}\\`).then(() => toast({ tone: "success", title: `Copied ${row.target}\\` })),
        "Could not copy",
      ),
    viewOnHub: (row) => guard(openUrl(hubUrl(row.spec)), "Could not open the browser"),
    save: (row) =>
      void persistProfile({
        id: newProfileId(),
        name: displayName(row.spec),
        spec: row.spec,
        auto_mount: false,
        use_stored_token: true,
        created_at: new Date().toISOString(),
        last_mounted_at: row.mount?.mounted_at ?? null,
      }).then((saved) => { if (saved) toast({ tone: "success", title: `Saved ${row.target}` }); }),
    forget: (row) => setForgetAsk(row),
    toggleAutoMount: (row) => row.profile && void persistProfile({ ...row.profile, auto_mount: !row.profile.auto_mount }),
  }), [doMount, guard, persistProfile, refresh, toast, unmount]);

  const lost = overview?.lost;
  const mountedCount = rows.filter((r) => r.mount?.state === "mounted").length;
  const savedOnly = rows.filter((r) => !r.mount).length;

  const statusNotice = overviewError ? (
    <Banner tone="danger" title="Could not refresh drive status" actions={<Button size="sm" onClick={() => void refresh()}>Retry</Button>}>
      {sentence(overviewError.message)}
    </Banner>
  ) : !overview ? (
    <div role="status" className="flex items-center gap-2 text-[13px] text-fg-2"><Spinner /> Checking available drives…</div>
  ) : null;
  const profileNotice = typeof profileStatus === "object" ? (
    <Banner tone="warn" title="Could not load saved drives" actions={<Button size="sm" onClick={() => void refreshProfiles()}>Retry</Button>}>
      {sentence(profileStatus.message)} Check the drive letter before mounting.
    </Banner>
  ) : null;
  const setup = driverInstalled === false ? (
    <Banner
      tone="warn"
      title="Install WinFsp to create drives"
      actions={
        <>
          <Button size="sm" variant="ghost" onClick={() => { setInstallMessage(null); void refresh(); }} disabled={installing}>Check again</Button>
          <Button size="sm" variant="primary" onClick={() => void installDriver()} loading={installing}>
            {installing ? (bundled ? "Installing…" : "Opening…") : bundled ? "Install WinFsp" : "Get WinFsp"}
          </Button>
        </>
      }
    >
      This Windows driver lets Explorer show your drives. Approve the installer once as administrator.
      {installMessage && <span role="alert" className="mt-1 block font-medium text-fg">{installMessage}</span>}
      {overview?.driver.error && <span className="mt-1 block">{sentence(overview.driver.error)}</span>}
    </Banner>
  ) : null;

  return (
    <>
      <PageHeader
        title="Drives"
        description={rows.length > 0
          ? [mountedCount > 0 && `${mountedCount} mounted`, savedOnly > 0 && `${savedOnly} saved`].filter(Boolean).join(" · ")
          : undefined}
        actions={!firstDrive && (
          <Button variant="primary" icon={<Plus className="size-4" />} onClick={() => onNew()} title="New drive (Ctrl+N)">
            New drive
          </Button>
        )}
      />

      <div className="flex flex-col gap-3">
        {statusNotice}
        {profileNotice}
        {overview?.foreground_unavailable && !overviewError && (
          <Banner tone="warn" title="Some foreground drives are unavailable">
            One or more foreground mount hosts did not respond. Drives from other hosts are shown below.
          </Banner>
        )}
        {setup}

        {overview?.elevated && (
          <Banner tone="warn" title="Running as administrator">
            Drives created now are only visible to apps that also run as administrator, not to Explorer. Start hf-mount
            normally to use the drives in Explorer.
          </Banner>
        )}

        {lost && (
          <Banner
            tone="warn"
            title="The mount service stopped unexpectedly"
            actions={
              <>
                <Button size="sm" variant="ghost" onClick={() => guard(api.openPath("recovered"), "Could not open the folder")}>
                  Recovered files
                </Button>
                <Button size="sm" onClick={() => guard(api.dismissLost().finally(() => void refresh()), "Could not dismiss")}>
                  Dismiss
                </Button>
              </>
            }
          >
            {plural(lost.mounts.length, "drive")} disconnected: {lost.mounts.map((m) => m.target).join(", ")}. Mount
            them again below. Changes that had not finished uploading are kept in the recovered files folder.
          </Banner>
        )}

        {overview && profileStatus === "loading" && (
          <div className="flex items-center gap-2 py-4 text-[13px] text-fg-2" role="status">
            <Spinner /> Loading saved drives…
          </div>
        )}

        {firstDrive && <EmptyState onNew={onNew} letter={defaultLetter(free, profiles)} ready={!!driverInstalled} />}

        {rows.length > 0 && (
          <div className="flex flex-col gap-2.5" role="list" aria-label="Drives">
            {rows.map((row) => (
              <div role="listitem" key={row.key}>
                <DriveCard row={row} busy={busy[row.target]} letterBusy={letterTaken(row, rows, free)} actions={actions} />
              </div>
            ))}
          </div>
        )}
      </div>

      <Suspense fallback={null}>
        {draft && (
          <NewDriveDialog
            open
            onOpenChange={(open) => !open && onClose()}
            initial={draft}
            freeLetters={free}
            profiles={profiles}
            account={account}
            driverInstalled={!!driverInstalled}
            loading={loading}
            reconnectOnStart={settings?.reconnect_on_start}
            notice={<>{statusNotice}{setup}{profileNotice}</>}
            onRefresh={() => void refresh()}
            onSubmit={(req) => doMount(req)}
            onSignIn={setAccount}
            onInstallDriver={() => void installDriver()}
          />
        )}
      </Suspense>

      <ConfirmDialog
        open={!!forceAsk}
        onOpenChange={(o) => !o && setForceAsk(null)}
        title={`Files are open on ${forceAsk?.row.target ?? ""}`}
        body={
          <>
            <p>{forceAsk?.message}</p>
            <p className="mt-2">
              Close the apps using the drive first. If you unmount anyway, those apps lose access; finished changes are
              still uploaded, and anything that cannot be uploaded is kept in the recovered files folder.
            </p>
          </>
        }
        confirmLabel="Unmount anyway"
        danger
        busy={!!forceAsk && busy[forceAsk.row.target] === "unmounting"}
        onConfirm={() => forceAsk && void unmount(forceAsk.row, true)}
      />

      <ConfirmDialog
        open={!!forgetAsk}
        onOpenChange={(o) => !o && setForgetAsk(null)}
        title={`Remove ${forgetAsk?.profile?.name ?? ""} from saved drives?`}
        body={
          forgetAsk?.mount
            ? "The drive stays mounted for now; it will not appear in the list after it is unmounted. Cached data and files in the repository are not affected."
            : "It will no longer be listed or mounted at startup. Cached data and files in the repository are not affected."
        }
        confirmLabel="Remove"
        onConfirm={() => {
          const p = forgetAsk?.profile;
          setForgetAsk(null);
          if (p)
            void api
              .deleteProfile(p.id)
              .then(setProfiles)
              .catch((e) => toast({ tone: "error", title: "Could not remove", body: errorInfo(e).message }));
        }}
      />
    </>
  );
}

function EmptyState({ onNew, letter, ready }: {
  onNew: (initial?: NewDriveInitial) => void;
  letter: string;
  ready: boolean;
}) {
  return (
    <Card>
      <div className="flex items-start gap-5 p-7 max-[880px]:gap-4 max-[880px]:p-5">
        <div className="grid size-14 shrink-0 place-items-center rounded-[14px] border border-dashed border-border-strong bg-surface-2" aria-hidden>
          {letter ? <span className="font-mono text-lg font-semibold">{letter}</span> : <HardDrive className="size-5" />}
        </div>
        <div>
          <h2 className="text-[18px] font-semibold tracking-[-0.015em]">Mount your first drive</h2>
          <p className="mt-1 max-w-[52ch] text-[13.5px] leading-relaxed text-fg-2">
            {letter
              ? <>Choose a Hugging Face repository or bucket to open in Explorer. Files download as you read them.</>
              : "No drive letter is available. Disconnect an unused drive, then choose a letter."}
          </p>
          <div className="mt-4 flex flex-wrap items-center gap-3">
            <Button variant={ready && letter ? "primary" : "secondary"} icon={<Plus className="size-4" />} onClick={() => onNew()}>
              New drive
            </Button>
            <span className="text-[12px] text-fg-3"><Kbd>Ctrl</Kbd> <Kbd>N</Kbd></span>
          </div>
        </div>
      </div>
      <section className="border-t border-border px-7 pb-4 pt-5 max-[880px]:px-5" aria-label="Public examples">
        <h3 className="mb-2 text-[13px] font-medium text-fg-2">Try a public repository without signing in</h3>
        {SUGGESTIONS.map((sample) => {
          const Icon = sample.source_type === "model" ? Box : Database;
          return (
            <button
              key={sample.id}
              type="button"
              onClick={() => onNew(sample)}
              className="-mx-2 flex w-[calc(100%+1rem)] items-center gap-3 rounded-[10px] px-2 py-2.5 text-left hover:bg-surface-2"
            >
              <Icon className="size-4 shrink-0 text-fg-2" aria-hidden />
              <span className="min-w-0 flex-1 truncate font-mono text-[13px]">{sample.id}</span>
              <span className="text-[12.5px] text-fg-3">{sample.source_type === "model" ? "Model" : "Dataset"}</span>
              <ArrowRight className="size-4 shrink-0 text-fg-2" aria-hidden />
            </button>
          );
        })}
      </section>
    </Card>
  );
}
