import { act, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { api } from "../lib/api";
import * as native from "../lib/native";
import type { AccountStatus, MountInfo, Overview, Profile } from "../lib/types";

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}

const sample: Profile = {
  id: "p1", name: "Example", auto_mount: false, use_stored_token: true, created_at: "now",
  spec: { id: "org/example", source_type: "model", target: "Z:", read_only: true },
};
const mounted: MountInfo = {
  id: "m1", spec: sample.spec, state: "mounted", host_kind: "supervisor", host_pid: 11, requested_at: "now",
};

describe("setting up a drive", () => {
  let status: Overview;

  beforeEach(() => {
    status = {
      driver: { installed: true, bundled_installer: true }, supervisor: null,
      mounts: [], lost: null, elevated: false, free_letters: ["X:", "Y:", "Z:"],
    };
    vi.spyOn(api, "overview").mockImplementation(async () => structuredClone(status));
    vi.spyOn(api, "profiles").mockResolvedValue([]);
    vi.spyOn(api, "accountStatus").mockResolvedValue({ state: "signed_out" });
    vi.spyOn(api, "validateSpec").mockImplementation(async (s) => s);
    vi.spyOn(api, "startMount").mockImplementation(async (spec) => {
      const mount = { ...mounted, spec };
      status.mounts.push(mount);
      status.free_letters = status.free_letters.filter((t) => t !== spec.target);
      return mount;
    });
    vi.spyOn(api, "saveProfile").mockImplementation(async (p) => [p]);
    vi.spyOn(api, "installDriver").mockImplementation(async () => { status.driver.installed = true; });
    vi.spyOn(api, "signIn").mockResolvedValue({ state: "signed_in", account: { name: "demo", orgs: [] } });
  });

  afterEach(() => vi.restoreAllMocks());

  it("uses a single starting action, defers Settings metadata, and does not reopen a cancelled shortcut", async () => {
    const user = userEvent.setup();
    const info = vi.spyOn(api, "appInfo");
    render(<App />);
    await screen.findByText("Mount your first drive");
    expect(screen.getAllByRole("button", { name: "New drive" })).toHaveLength(1);
    expect(info).not.toHaveBeenCalled();
    await user.keyboard("{Control>}n{/Control}");
    await screen.findByRole("dialog");
    await user.keyboard("{Escape}{Control>}4{/Control}");
    await screen.findByRole("heading", { name: "Settings" });
    expect(info).toHaveBeenCalledTimes(1);
    await user.keyboard("{Control>}1{/Control}");
    await screen.findByText("Mount your first drive");
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("waits for saved letters even if Ctrl+N gets there first", async () => {
    const user = userEvent.setup();
    const profiles = deferred<Profile[]>();
    vi.mocked(api.profiles).mockReturnValueOnce(profiles.promise);
    render(<App />);
    await screen.findByText("Loading saved drives…");
    expect(screen.queryByText("Mount your first drive")).toBeNull();
    await user.keyboard("{Control>}n{/Control}");
    const field = await screen.findByLabelText("Drive letter");
    expect(field).toBeDisabled();
    await user.type(screen.getByLabelText("Repository"), "org/demo{Enter}");
    expect(api.startMount).not.toHaveBeenCalled();
    await act(async () => profiles.resolve([sample]));
    expect(field).toHaveValue("Y:");
    expect(screen.getByLabelText("Repository")).toHaveValue("org/demo");
  });

  it("pins a suggested letter across sign-in and warns instead of switching when it is taken", async () => {
    const user = userEvent.setup();
    const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    async function refreshLetters(letters: string[]) {
      status.free_letters = letters;
      for (const state of ["hidden", "visible"] as const) {
        visibility.mockReturnValue(state);
        await act(async () => { document.dispatchEvent(new Event("visibilitychange")); });
      }
    }

    status.free_letters = ["X:", "Y:"];
    render(<App />);
    await user.click(await screen.findByRole("button", { name: /gpt2/ }));
    expect(await screen.findByLabelText("Drive letter")).toHaveValue("Y:");
    await user.click(screen.getByRole("button", { name: "Sign in" }));
    await refreshLetters(["X:", "Y:", "Z:"]);
    await user.type(screen.getByLabelText("Access token"), "hf_synthetic_fixture_only{Enter}");
    expect(await screen.findByLabelText("Drive letter")).toHaveValue("Y:");
    expect(screen.getByRole("option", { name: "Z:" })).toBeInTheDocument();

    await refreshLetters(["X:", "Z:"]);
    expect(screen.getByLabelText("Drive letter")).toHaveValue("Y:");
    expect(screen.getByRole("alert")).toHaveTextContent("Y: is now in use");
    expect(screen.getByRole("button", { name: "Mount as Y:" })).toBeDisabled();
    await user.keyboard("{Enter}");
    expect(api.startMount).not.toHaveBeenCalled();
    await user.selectOptions(screen.getByLabelText("Drive letter"), "X:");
    await refreshLetters(["X:", "Y:", "Z:"]);
    await user.click(screen.getByRole("button", { name: "Mount as X:" }));
    expect(api.startMount).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ target: "X:" }), true);
  });

  it("keeps an explicit letter when a profile retry changes the available choices", async () => {
    const user = userEvent.setup();
    vi.mocked(api.profiles).mockRejectedValueOnce({ code: "internal", message: "Saved drives unavailable" });
    render(<App />);
    await screen.findByText("Could not load saved drives");
    await user.click(screen.getByRole("button", { name: "New drive" }));
    const dialog = within(await screen.findByRole("dialog"));
    await user.selectOptions(dialog.getByLabelText("Drive letter"), "Y:");
    await user.type(dialog.getByLabelText("Repository"), "org/demo");
    status.free_letters = ["Z:"];
    await user.click(dialog.getByRole("button", { name: "Retry" }));
    expect(api.profiles).toHaveBeenCalledTimes(2);
    expect(dialog.getByLabelText("Drive letter")).toHaveValue("Y:");
    // A drive can disappear between the user's selection and the mount.
    vi.mocked(api.startMount).mockRejectedValueOnce({ code: "target_in_use", message: "Drive occupied" });
    await user.click(dialog.getByRole("button", { name: "Mount as Y:" }));
    expect(await dialog.findByText(/Y: is now in use/)).toBeInTheDocument();
    expect(dialog.getByRole("button", { name: "Mount as Y:" })).toBeDisabled();
    await user.type(dialog.getByLabelText("Repository"), "{Enter}");
    expect(api.startMount).toHaveBeenCalledTimes(1);
    await user.selectOptions(dialog.getByLabelText("Drive letter"), "Z:");
    expect(dialog.getByRole("button", { name: "Mount as Z:" })).toBeEnabled();
  });

  it("keeps each setup action available alongside drive status and profile errors", async () => {
    const user = userEvent.setup();
    status.driver.installed = false;
    status.status_error = { code: "host_unavailable", message: "Host unavailable" };
    vi.mocked(api.profiles).mockRejectedValueOnce({ code: "internal", message: "Could not read profiles" });
    render(<App />);
    await screen.findByText("Could not load saved drives");
    await user.click(screen.getByRole("button", { name: "New drive" }));
    const dialog = within(await screen.findByRole("dialog"));
    const retry = (name: string) => within(dialog.getByRole("region", { name })).getByRole("button", { name: "Retry" });
    expect(dialog.getByRole("button", { name: "Mount as Z:" })).toBeDisabled();
    await user.click(dialog.getByRole("button", { name: "Install WinFsp" }));
    expect(api.installDriver).toHaveBeenCalledTimes(1);
    expect(dialog.queryByText("Install WinFsp to create drives")).toBeNull();
    await user.click(retry("Could not load saved drives"));
    expect(api.profiles).toHaveBeenCalledTimes(2);
    delete status.status_error;
    await user.click(retry("Could not refresh drive status"));
    expect(dialog.queryByText("Could not refresh drive status")).toBeNull();
    expect(api.startMount).not.toHaveBeenCalled();
  });

  it("keeps the sample through a cancelled WinFsp installer and waits for the refreshed status", async () => {
    const user = userEvent.setup();
    status.driver.installed = false;
    vi.mocked(api.installDriver).mockRejectedValueOnce({ code: "internal", message: "Installer cancelled" });
    render(<App />);
    await user.click(await screen.findByRole("button", { name: /fineweb-edu/ }));
    const dialog = within(await screen.findByRole("dialog"));
    await user.type(dialog.getByLabelText("Repository"), "{Enter}");
    expect(api.startMount).not.toHaveBeenCalled();
    expect(dialog.getByRole("button", { name: "Mount as Z:" })).toBeDisabled();
    await user.click(dialog.getByRole("button", { name: "Install WinFsp" }));
    expect(await dialog.findByRole("alert")).toHaveTextContent("Installer cancelled.");
    await user.click(dialog.getByRole("button", { name: "Install WinFsp" }));
    expect(dialog.getByRole("button", { name: "Mount as Z:" })).toBeEnabled();
    expect(dialog.getByLabelText("Repository")).toHaveValue("HuggingFaceFW/fineweb-edu");
    expect(dialog.getByRole("radio", { name: "Dataset" })).toHaveAttribute("aria-checked", "true");
    expect(api.startMount).not.toHaveBeenCalled();
  });

  it("rechecks an external install without installing or mounting anything itself", async () => {
    const user = userEvent.setup();
    const open = vi.spyOn(native, "openUrl").mockResolvedValue();
    status.driver = { installed: false, bundled_installer: false };
    render(<App />);
    await user.click(await screen.findByRole("button", { name: "Get WinFsp" }));
    expect(open).toHaveBeenCalledWith(native.WINFSP_URL);
    status.driver.installed = true;
    await user.click(screen.getByRole("button", { name: "Check again" }));
    expect(screen.queryByText("Install WinFsp to create drives")).toBeNull();
    expect(api.installDriver).not.toHaveBeenCalled();
    expect(api.startMount).not.toHaveBeenCalled();
  });

  it("keeps the draft on sign-in, ignores a late startup read and waits for explicit retry", async () => {
    const user = userEvent.setup();
    const startup = deferred<AccountStatus>();
    vi.mocked(api.accountStatus).mockReturnValueOnce(startup.promise);
    vi.mocked(api.startMount).mockRejectedValueOnce({ code: "auth_required", message: "This dataset needs a token" });
    render(<App />);
    await screen.findByText("Mount your first drive");
    await user.click(screen.getByRole("button", { name: "New drive" }));
    await user.click(await screen.findByLabelText("Repository"));
    await user.paste("https://huggingface.co/datasets/org/private/tree/release/records");
    await user.selectOptions(screen.getByLabelText("Drive letter"), "X:");
    await user.click(screen.getByRole("switch", { name: "Mount when hf-mount starts" }));
    await user.click(screen.getByRole("button", { name: "Mount as X:" }));
    await user.click(within(await screen.findByRole("alert")).getByRole("button", { name: "Sign in" }));
    const token = screen.getByLabelText("Access token");
    expect(token).toHaveFocus();
    expect(token).toHaveAttribute("type", "password");
    await user.type(token, "hf_synthetic_fixture_only");
    await user.keyboard("{Control>}2{/Control}{Enter}");
    await screen.findByText("Signed in as demo");
    await act(async () => startup.resolve({ state: "signed_out" }));
    expect(screen.getByText("Signed in as demo")).toBeInTheDocument();
    expect(screen.getByLabelText("Repository")).toHaveValue("org/private");
    expect(screen.getByLabelText("Revision")).toHaveValue("release");
    expect(screen.getByLabelText("Folder")).toHaveValue("records");
    expect(screen.getByLabelText("Drive letter")).toHaveValue("X:");
    expect(api.startMount).toHaveBeenCalledTimes(1);
    await user.click(screen.getByRole("button", { name: "Mount as X:" }));
    expect(await screen.findByRole("article", { name: /X:/ })).toHaveTextContent("Mounted");
    expect(api.saveProfile).toHaveBeenCalledWith(expect.objectContaining({
      auto_mount: true, spec: {
        id: "org/private", revision: "release", source_type: "dataset", read_only: true, target: "X:", subfolder: "records",
      },
    }));
  });

  it("rejects duplicate mounts and doesn't dismiss a request in flight", async () => {
    const user = userEvent.setup();
    const gate = deferred<MountInfo>();
    vi.mocked(api.startMount).mockReturnValueOnce(gate.promise);
    render(<App />);
    await user.click(await screen.findByRole("button", { name: /gpt2/ }));
    await user.click(await screen.findByRole("button", { name: "Mount as Z:" }));
    expect(screen.getByRole("button", { name: "Mounting…" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Close" })).toBeDisabled();
    await user.keyboard("{Escape}{Enter}{Control>}2{/Control}");
    expect(screen.getByRole("dialog")).toBeInTheDocument();
    expect(api.startMount).toHaveBeenCalledTimes(1);
    await act(async () => gate.resolve(mounted));
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("does not reuse a previous folder or type for a new Hub link", async () => {
    const user = userEvent.setup();
    render(<App />);
    await user.click(await screen.findByRole("button", { name: /gpt2/ }));
    const field = await screen.findByLabelText("Repository");
    await user.clear(field);
    await user.paste("https://huggingface.co/datasets/org/release/tree/v1/test");
    expect(screen.getByLabelText("Folder")).toHaveValue("test");
    await user.clear(field);
    await user.paste("https://huggingface.co/org/fresh");
    await user.click(screen.getByRole("button", { name: "Sign in" }));
    await user.keyboard("{Escape}");
    expect(screen.getByLabelText("Repository")).toHaveValue("org/fresh");
    expect(api.signIn).not.toHaveBeenCalled();
    await user.click(screen.getByRole("button", { name: "Mount as Z:" }));
    expect(api.startMount).toHaveBeenCalledWith({
      id: "org/fresh", source_type: "model", subfolder: null, revision: null, target: "Z:", read_only: true,
    }, true);
  });

  it("waits for a free letter and supports manual recheck", async () => {
    const user = userEvent.setup();
    status.free_letters = [];
    render(<App />);
    await user.click(await screen.findByRole("button", { name: /gpt2/ }));
    const dialog = within(await screen.findByRole("dialog"));
    expect(dialog.getByRole("alert")).toHaveTextContent("No drive letter is free");
    expect(dialog.getByLabelText("Drive letter")).toBeDisabled();
    await user.keyboard("{Enter}");
    expect(api.startMount).not.toHaveBeenCalled();
    status.free_letters = ["X:"];
    await user.click(dialog.getByRole("button", { name: "Check again" }));
    expect(dialog.getByRole("button", { name: "Mount as X:" })).toBeEnabled();
  });

  it("doesn't run a second action while clearing a failed mount for retry", async () => {
    const user = userEvent.setup();
    const dismiss = deferred<void>();
    status.mounts = [{ ...mounted, state: "failed", error: { code: "network", message: "Offline" } }];
    vi.spyOn(api, "dismissMount").mockReturnValueOnce(dismiss.promise);
    render(<App />);
    await user.click(await screen.findByRole("button", { name: "Try again" }));
    expect(screen.getByRole("button", { name: "Try again" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Dismiss" })).toBeDisabled();
    expect(api.startMount).not.toHaveBeenCalled();
    status.mounts = [];
    await act(async () => dismiss.resolve());
    expect(api.startMount).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("article")).toHaveTextContent("Mounted");
  });

  it("retries the original unsaved spec exactly once if the host forgot the failure", async () => {
    const user = userEvent.setup();
    const spec = { ...mounted.spec, revision: "release", subfolder: "weights" };
    status.mounts = [{ ...mounted, spec, state: "failed", error: { code: "network", message: "Offline" } }];
    vi.spyOn(api, "dismissMount").mockRejectedValueOnce({ code: "not_mounted", message: "No record" });
    render(<App />);
    const retry = await screen.findByRole("button", { name: "Try again" });
    status.mounts = [];
    await user.click(retry);
    expect(api.dismissMount).toHaveBeenCalledExactlyOnceWith("Z:");
    expect(api.startMount).toHaveBeenCalledExactlyOnceWith(spec, true);
    expect(api.saveProfile).not.toHaveBeenCalled();
    expect(screen.getByRole("article")).toHaveTextContent("Mounted");
  });

  it("stops and reports a real dismissal error without starting the mount", async () => {
    const user = userEvent.setup();
    status.mounts = [{ ...mounted, state: "failed", error: { code: "network", message: "Offline" } }];
    vi.spyOn(api, "dismissMount").mockRejectedValueOnce({ code: "host_unavailable", message: "Service stopped" });
    render(<App />);
    await user.click(await screen.findByRole("button", { name: "Try again" }));
    expect(await screen.findByText("Service stopped.")).toBeInTheDocument();
    expect(api.startMount).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Try again" })).toBeEnabled();
  });

  it("never confirms a failed profile save", async () => {
    const user = userEvent.setup();
    status.mounts = [mounted];
    vi.mocked(api.saveProfile).mockRejectedValueOnce({ code: "internal", message: "Disk full" });
    render(<App />);
    await user.click(await screen.findByRole("button", { name: "More actions for Z:" }));
    await user.click(await screen.findByRole("menuitem", { name: "Save to my drives" }));
    await screen.findByText("Could not save the drive");
    expect(screen.queryByText("Saved Z:")).toBeNull();
  });
});
