import { test, expect } from "bun:test";
import { existsSync } from "node:fs";
import { chmod, mkdir, mkdtemp, readFile, realpath, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

const source = (await readFile(new URL("../defaults/mods/worktree/main.js", import.meta.url), "utf8"))
  .replace(/^import .*;\n/gm, "").replace("export default class Worktree", "class Worktree");

// Execute conditional builders and retain text, without native GPUI layout.
function element() {
  const node = { id: "", children: [] as any[] };
  const el: any = new Proxy(node, { get: (_, method) => {
    if (method === "node") return node;
    return (...args: any[]) => {
      if (method === "id") node.id = args[0];
      if (method === "child") node.children.push(args[0]?.node ?? args[0]);
      if (method === "children") node.children.push(...args[0].map((child: any) => child?.node ?? child));
      if (method === "when" && args[0]) args[1](el);
      return el;
    };
  } });
  return el;
}
function textOf(node: any): string {
  return typeof node === "string" ? node : (node?.children ?? []).map(textOf).join(" ");
}
function rowsOf(node: any): any[] {
  return node?.id?.match(/^wt-\d+$/) ? [node] : (node?.children ?? []).flatMap(rowsOf);
}

function harness(focusedMachine: string | null = null, raw: string | null = null, overrides: Record<string, unknown> = {}) {
  let spaceList: any[] = [];
  let paneList: any[] = [];
  const reads = { spaces: 0, panes: 0 };
  const writes: unknown[] = [];
  const destinations: (string | null)[] = [];
  const executions: any[] = [];
  const globals = {
    View: class {}, div: element, v_flex: element, h_flex: element,
    Input: { new: element }, Scrollbar: { vertical: element }, theme: () => ({}),
    appHome: () => "/app", readTextFile: async () => raw,
    spaces: () => { reads.spaces++; return structuredClone(spaceList); },
    panes: () => { reads.panes++; return structuredClone(paneList); },
    props: () => ({ overlay: "overlay" }), closeOverlay: () => {},
    run: (command: string, args: any) => {
      writes.push([command, args]);
      if (command === "space.new") destinations.push(args.machine === "" ? null : args.machine ?? focusedMachine);
    },
    exec: async (command: string, args: string[], options: any) => {
      executions.push({ command, args, ...options });
      return { code: 0, stdout: "", stderr: "" };
    },
    ...overrides,
  };
  const { Worktree, root, cut } = new Function(...Object.keys(globals), `${source}; return { Worktree, root, cut };`)(...Object.values(globals));
  const worktree = new Worktree();
  Object.assign(worktree, { opening: true, text: "", at: 0, repo: { name: "repo" }, userHome: "/home/user", root: "/home/user/.herdr/worktrees" });
  return { worktree, root, cut, reads, writes, destinations, executions, snapshot: (spaces: unknown[], panes: unknown[]) => { spaceList = spaces; paneList = panes; } };
}

test("open render reads spaces and panes once and refreshes both on the next render", () => {
  const { worktree, reads, snapshot } = harness();
  worktree.list = Array.from({ length: 80 }, (_, i) => ({ path: `/repo/wt-${i}`, branch: `branch-${i}`, at: 0 }));
  const spaces = worktree.list.map((c: any, i: number) => ({ id: `s${i}`, tabs: [{ id: `tab${i}` }] }));
  const panes = worktree.list.map((c: any, i: number) => ({ tab: `tab${i}`, cwd: `${c.path}/src` }));
  snapshot(spaces, panes);
  const first = rowsOf(worktree.render({}).node);
  expect(reads).toEqual({ spaces: 1, panes: 1 });
  expect(first).toHaveLength(80);
  for (let i = 0; i < first.length; i++) {
    expect(textOf(first[i])).toContain(`branch-${i}`);
    expect(textOf(first[i])).toContain(" open ");
  }
  snapshot(spaces.slice(0, -1), panes.map((p: any, i: number) => i === 0 ? { ...p, cwd: "/elsewhere" } : p));
  const second = rowsOf(worktree.render({}).node);
  expect(reads).toEqual({ spaces: 2, panes: 2 });
  expect(textOf(second[0])).not.toContain(" open ");
  expect(textOf(second[79])).not.toContain(" open ");
  expect(textOf(second[1])).toContain(" open ");
});

test("open clicks read fresh snapshots once and select an existing space or create one", () => {
  const { worktree, reads, writes, snapshot } = harness();
  const checkout = { path: "/repo/worktree", branch: "branch", at: 0 };
  worktree.list = [checkout];
  snapshot([], []);
  worktree.render({});
  snapshot([{ id: "existing", tabs: [{ id: "tab" }] }], [{ tab: "tab", cwd: checkout.path }]);
  worktree.open(checkout);
  expect(reads).toEqual({ spaces: 2, panes: 2 });
  expect(writes).toEqual([["space.select", { id: "existing" }]]);
  snapshot([], []);
  worktree.open(checkout);
  expect(reads).toEqual({ spaces: 3, panes: 3 });
  expect(writes[1]).toEqual(["space.new", { folder: checkout.path, machine: "" }]);
  worktree.open(undefined);
  expect(reads).toEqual({ spaces: 3, panes: 3 });
});

for (const on of [undefined, null, "server"]) {
  for (const focused of [null, "server"]) {
    test(`create and open stay on ${on ?? "local"} while ${focused ?? "local"} is focused`, async () => {
      const { worktree, destinations, executions } = harness(focused);
      Object.assign(worktree, {
        on, text: "feature", repo: { name: "repo", main: "/repo", top: "/repo" }, list: [],
      });
      expect(await worktree.create()).toBe("");
      expect(executions).toHaveLength(2);
      expect(executions.every(e => (e.on ?? null) === (on ?? null))).toBe(true);
      expect(executions[1].args).toEqual(["worktree", "add", "/home/user/.herdr/worktrees/repo/feature", "feature"]);
      worktree.open({ path: "/repo/existing" });
      expect(destinations).toEqual([on ?? null, on ?? null]);
    });
  }
}

for (const [branch, folder] of [
  ["음악수행", "음악수행"], ["쪼지학", "쪼지학"],
  ["हिन्दी", "हिन्दी"], ["हिंदी", "हिंदी"],
  ["का", "का"], ["कि", "कि"],
  ["বাংলা", "বাংলা"],
  ["feature/हिन्दी", "feature-हिन्दी"],
  ["feature/음악수행-１２٣", "feature-음악수행-１２٣"],
  ["음악수행".normalize("NFD"), "음악수행"],
  ["feature/ASCII_1.2--fix", "feature-ASCII_1.2--fix"],
]) {
  test(`branch ${branch} uses folder ${folder}`, async () => {
    const { worktree, executions, writes } = harness();
    Object.assign(worktree, { text: branch, repo: { name: "repo", main: "/repo", top: "/repo" } });
    expect(await worktree.create()).toBe("");
    const path = `/home/user/.herdr/worktrees/repo/${folder}`;
    expect(executions[1].args).toEqual(["worktree", "add", path, branch]);
    expect(writes[0][1].folder).toBe(path);
  });
}

test("symbol-only branches get stable distinct non-empty folders", async () => {
  const folders: string[] = [];
  for (const branch of ["🎵", "🎶", "🎵"]) {
    const { worktree, executions } = harness();
    Object.assign(worktree, { text: branch, repo: { name: "repo", main: "/repo", top: "/repo" } });
    expect(await worktree.create()).toBe("");
    const path = executions[1].args[2];
    expect(path).toMatch(/\/repo\/branch-[0-9a-f]{8}$/);
    folders.push(path);
  }
  expect(folders[0]).toBe(folders[2]);
  expect(folders[0]).not.toBe(folders[1]);
});

test("space matching keeps deepest checkout, machine, live-folder and fallback rules", () => {
  const { worktree, reads, writes, snapshot } = harness();
  const paths = ["C:/repo", "C:/repo/nested", "C:/repo/fallback", "C:/repo-other"];
  worktree.list = paths.map(path => ({ path }));
  snapshot([
    { id: "remote", machine: "server", folder: paths[0] },
    { id: "nested", folder: paths[0], tabs: [{ id: "tab" }] },
    { id: "fallback", folder: paths[2] },
    { id: "other", folder: paths[3] },
  ], [
    { tab: "tab" },
    { tab: "tab", cwd: "C:\\repo\\nested\\src" },
    { tab: "tab", cwd: paths[0] },
  ]);
  for (const checkout of worktree.list) worktree.open(checkout);
  expect(writes).toEqual([
    ["space.new", { folder: paths[0], machine: "" }],
    ["space.select", { id: "nested" }],
    ["space.select", { id: "fallback" }],
    ["space.select", { id: "other" }],
  ]);
  worktree.on = "server";
  worktree.open(worktree.list[0]);
  expect(writes[4]).toEqual(["space.select", { id: "remote" }]);
  expect(reads).toEqual({ spaces: 5, panes: 5 });
});

test("a bare repo hidden beside its worktrees is named after its project", async () => {
  const replies: Record<string, string> = {
    "--show-toplevel": "/home/user/project/topic",
    "--git-common-dir": "/home/user/project/.bare",
  };
  const exec = async (_command: string, args: string[]) => ({ code: 0, stdout: replies[args.at(-1)!] + "\n", stderr: "" });
  const globals = { View: class {}, div: element, v_flex: element, h_flex: element, Input: { new: element }, Scrollbar: { vertical: element }, theme: () => ({}), exec };
  const repoOf = new Function(...Object.keys(globals), `${source}; return repoOf;`)(...Object.values(globals));
  expect(await repoOf("/home/user/project/topic", null)).toEqual({
    top: "/home/user/project/topic", main: "/home/user/project/.bare", name: "project", linked: true,
  });
});

test("configured roots drive both the checkout and its space, expanding the target home", async () => {
  for (const [directory, userHome, on, expected] of [
    [undefined, "/home/user", null, "/home/user/.herdr/worktrees"],
    ["~/Developer/worktrees", "/home/remote", "server", "/home/remote/Developer/worktrees"],
    ["/srv/worktrees/", "/home/remote", "server", "/srv/worktrees"],
    ["C:\\Developer\\Work Trees\\", "C:\\Users\\user", null, "C:/Developer/Work Trees"],
    ["~\\Developer\\worktrees", "C:\\Users\\user", "server", "C:/Users/user/Developer/worktrees"],
    ["~", "/home/user", null, "/home/user"],
    ["/", "/home/user", null, ""],
  ] as const) {
    const { worktree, root, executions, writes } = harness(null, JSON.stringify({ worktrees: { directory } }));
    Object.assign(worktree, { opening: false, on, userHome, text: "feature/new", repo: { name: "repo", main: "/repo", top: "/repo" }, root: await root(userHome) });
    const folder = `${expected}/repo/feature-new`;
    expect(await worktree.create()).toBe("");
    expect(executions[1].args).toEqual(["worktree", "add", folder, "feature/new"]);
    expect(executions[1].on).toBe(on);
    expect(writes).toEqual([["space.new", { folder, machine: on ?? "", tab: undefined, argv: undefined }]]);
    expect(textOf(worktree.render({}).node)).toContain(`${expected.replace(userHome.replace(/\\/g, "/"), "~")}/repo/`);
  }
});

test("missing settings keep the old location, while invalid directories cannot create elsewhere", async () => {
  expect(await harness().root("/home/user")).toBe("/home/user/.herdr/worktrees");
  for (const directory of ["", "   ", 42, {}, "relative/worktrees", "C:relative"]) {
    const { root } = harness(null, JSON.stringify({ worktrees: { directory } }));
    await expect(root("/home/user")).rejects.toThrow("worktrees.directory");
  }
  await expect(harness(null, "{").root("/home/user")).rejects.toThrow();
});

function execute(command: string, args: string[], { cwd }: { cwd: string }) {
  const result = Bun.spawnSync([command, ...args], { cwd, stdout: "pipe", stderr: "pipe" });
  return { code: result.exitCode, stdout: result.stdout.toString(), stderr: result.stderr.toString() };
}

function fixtureGit(cwd: string, ...args: string[]) {
  const result = execute("git", args, { cwd });
  if (result.code !== 0) throw new Error(result.stderr);
  return result.stdout.trim();
}

async function withLinkedCheckout(runTest: (main: string, linked: string) => Promise<void>) {
  const folder = await mkdtemp(join(process.platform === "linux" ? "/var/tmp" : tmpdir(), "herdr-worktree-"));
  try {
    const root = await realpath(folder);
    const main = join(root, "main"), linked = join(root, "linked with spaces");
    fixtureGit(root, "init", "--initial-branch=main", main);
    fixtureGit(main, "-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "--no-gpg-sign", "--allow-empty", "-m", "fixture");
    fixtureGit(main, "worktree", "add", "-b", "linked", linked);
    await runTest(main, linked);
  } finally {
    await rm(folder, { recursive: true, force: true });
  }
}

function removeDialog(folder: string, { branch, exec = execute, terminals = () => [], sleep = async () => {} }: {
  branch?: string; exec?: typeof execute; terminals?: () => { address: string; state: string }[]; sleep?: () => Promise<void>;
} = {}) {
  const closedSpaces: { id: string; checkoutPresent: boolean }[] = [];
  const closedOverlays: string[] = [];
  const { worktree, snapshot } = harness(null, null, {
    home: () => folder,
    props: () => ({ space: "target", action: "remove", overlay: "dialog", branch }),
    InputState: { new: () => ({ on() {}, focus() {} }) },
    run: (command: string, args: { id: string }) => {
      if (command === "space.close") closedSpaces.push({ id: args.id, checkoutPresent: existsSync(folder) });
    },
    closeOverlay: (id: string) => closedOverlays.push(id),
    terminals,
    exec,
  });
  snapshot([{ id: "target", name: "Worktree", folder, tabs: [{ id: "tab" }] }], [{ tab: "tab", terminal: "t1", cwd: folder }]);
  let pending = Promise.resolve();
  const cx = {
    notify() {},
    sleep,
    focus_handle: () => ({ focus() {} }),
    spawn: (task: (context: { notify(): void }) => Promise<void>) => { pending = task(cx); },
  };
  worktree.init({}, cx);
  return {
    worktree, closedSpaces, closedOverlays, ready: pending,
    enter: async () => { worktree.key({ key: "enter" }, cx); await pending; },
  };
}

test("remove leaves the main checkout and its space alone on Enter and with a branch prop", async () => {
  await withLinkedCheckout(async (main) => {
    for (const branch of [undefined, "main"]) {
      const dialog = removeDialog(main, { branch });
      await dialog.ready;
      if (!branch) await dialog.enter();
      expect(dialog.closedSpaces).toEqual([]);
      expect(dialog.closedOverlays).toEqual([]);
      expect(textOf(dialog.worktree.render({}).node)).toContain("This is the repository's main checkout");
      expect(dialog.worktree.error).toBe("");
      expect(existsSync(main)).toBe(true);
    }
  });
});

test("remove shows a locked checkout's reason and keeps the space open", async () => {
  await withLinkedCheckout(async (main, linked) => {
    fixtureGit(main, "worktree", "lock", "--reason", "Réservé for another machine\nLeave this checkout in place", linked);
    const dialog = removeDialog(linked);
    await dialog.ready;
    await dialog.enter();
    const message = textOf(dialog.worktree.render({}).node);
    expect(message).toContain("This worktree is locked:");
    expect(message).toContain("Réservé for another machine");
    expect(message).toContain("Leave this checkout in place");
    expect(dialog.closedSpaces).toEqual([]);
    expect(dialog.closedOverlays).toEqual([]);
    expect(existsSync(linked)).toBe(true);
  });
});

test("remove lets Git resolve the checkout when its listed path is spelled differently", async () => {
  await withLinkedCheckout(async (_main, linked) => {
    const top = fixtureGit(linked, "rev-parse", "--show-toplevel");
    const record = `worktree ${top}`;
    const differentlySpelled = record.replace(/linked with spaces$/, "LINKED WITH SPACES");
    expect(differentlySpelled).not.toBe(record);
    const dialog = removeDialog(linked, {
      exec: async (command, args, options) => {
        const result = await execute(command, args, options);
        if (args.includes("worktree") && args.includes("list") && args.includes("--porcelain")) {
          const records = result.stdout.split(/\r?\n/);
          expect(records).toContain(record);
          result.stdout = records.map(line => line === record ? differentlySpelled : line).join("\n");
        }
        return result;
      },
    });
    await dialog.ready;
    await dialog.enter();
    expect(dialog.worktree.error).toBe("");
    expect(dialog.closedSpaces).toEqual([{ id: "target", checkoutPresent: true }]);
    expect(existsSync(linked)).toBe(false);
  });
});

test("remove reports a late Git refusal after closing the space", async () => {
  await withLinkedCheckout(async (main, linked) => {
    const dialog = removeDialog(linked, {
      exec: (command, args, options) => {
        if (args[0] === "worktree" && args[1] === "remove") {
          fixtureGit(main, "worktree", "lock", "--reason", "locked just before removal", linked);
        }
        return execute(command, args, options);
      },
    });
    await dialog.ready;
    await dialog.enter();
    expect(dialog.worktree.error).toContain("locked just before removal");
    expect(dialog.closedSpaces).toEqual([{ id: "target", checkoutPresent: true }]);
    expect(dialog.closedOverlays).toEqual([]);
    expect(existsSync(linked)).toBe(true);
  });
});

// Records what is staged, in a throwaway repository.
function record(cwd: string) {
  const as = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
  fixtureGit(cwd, "update-ref", "HEAD", fixtureGit(cwd, ...as, "commit-tree", fixtureGit(cwd, "write-tree"), "-m", "fixture"));
}

test("remove warns about edits inside a submodule", async () => {
  await withLinkedCheckout(async (main, linked) => {
    const library = join(main, "..", "library");
    fixtureGit(main, "init", "--initial-branch=main", library);
    await writeFile(join(library, "a.txt"), "one");
    fixtureGit(library, "add", ".");
    record(library);
    fixtureGit(linked, "-c", "protocol.file.allow=always", "submodule", "add", library, "lib");
    record(linked);
    // As the app runs it: a status leaves out edits inside submodules.
    const exec: typeof execute = (command, args, options) => execute(command, args.flatMap(a => a === "status" ? [a, "--ignore-submodules=dirty"] : [a]), options);
    const clean = removeDialog(linked, { exec });
    await clean.ready;
    expect(clean.worktree.error).toBe("");
    expect(clean.worktree.dirty).toBe(false);
    await writeFile(join(linked, "lib", "a.txt"), "two");
    const dialog = removeDialog(linked, { exec });
    await dialog.ready;
    expect(dialog.worktree.error).toBe("");
    expect(dialog.worktree.dirty).toBe(true);
    expect(textOf(dialog.worktree.render({}).node)).toContain("It has uncommitted changes");
  });
});

for (const [what, settle] of [
  ["its git folder is gone", (lib: string) => writeFile(join(lib, ".git"), "gitdir: /nowhere\n")],
  ["its .git file is gone", (lib: string) => rm(join(lib, ".git"))],
] as const) {
  test(`remove stops when a submodule can't be checked: ${what}`, async () => {
    await withLinkedCheckout(async (main, linked) => {
      const library = join(main, "..", "library");
      fixtureGit(main, "init", "--initial-branch=main", library);
      await writeFile(join(library, "a.txt"), "one");
      fixtureGit(library, "add", ".");
      record(library);
      fixtureGit(linked, "-c", "protocol.file.allow=always", "submodule", "add", library, "lib");
      record(linked);
      const exec: typeof execute = (command, args, options) => execute(command, args.flatMap(a => a === "status" ? [a, "--ignore-submodules=dirty"] : [a]), options);
      // Breaks between opening the dialog and Enter, then before it opens.
      const open = removeDialog(linked, { exec });
      await open.ready;
      await settle(join(linked, "lib"));
      await open.enter();
      expect(open.worktree.error).toContain("Couldn't check submodule lib");
      const dialog = removeDialog(linked, { exec });
      await dialog.ready;
      await dialog.enter();
      expect(dialog.worktree.error).toContain("Couldn't check submodule lib");
      expect([...open.closedSpaces, ...dialog.closedSpaces]).toEqual([]);
      expect(existsSync(join(linked, "lib", "a.txt"))).toBe(true);
    });
  });
}

test("remove leaves out submodules that were never checked out", async () => {
  await withLinkedCheckout(async (main, linked) => {
    const head = fixtureGit(linked, "rev-parse", "HEAD");
    fixtureGit(linked, "update-index", "--add", "--cacheinfo", `160000,${head},lib`);
    record(linked);
    await mkdir(join(linked, "lib"));
    const dialog = removeDialog(linked);
    await dialog.ready;
    expect(dialog.worktree.error).toBe("");
    await dialog.enter();
    expect(dialog.worktree.error).toBe("");
    expect(existsSync(linked)).toBe(false);
  });
});

for (const [what, settle, stops] of [
  ["a broken .git folder", async (lib: string) => { await mkdir(join(lib, ".git", "objects"), { recursive: true }); await writeFile(join(lib, ".git", "HEAD"), "broken\n"); }, true],
  ["a .git folder that can't be opened", async (lib: string) => { await mkdir(join(lib, ".git", "objects"), { recursive: true }); await chmod(join(lib, ".git"), 0); }, true],
  ["a folder that can't be opened", async (lib: string) => { await mkdir(join(lib, "src")); await chmod(join(lib, "src"), 0); }, true],
  ["a .git link to nowhere", (lib: string) => symlink("/nowhere", join(lib, ".git")), true],
  ["a link named like one of the worktree's files", (lib: string) => symlink("/nowhere", join(lib, "top.txt")), true],
  ["an empty file named like one of the worktree's", (lib: string) => writeFile(join(lib, "top.txt"), ""), true],
  ["an empty .git file", (lib: string) => writeFile(join(lib, ".git"), ""), true],
  ["an empty file", (lib: string) => writeFile(join(lib, "__init__.py"), ""), true],
  ["a file named like one of the worktree's", (lib: string) => writeFile(join(lib, "top.txt"), "work"), true],
  ["the system's own files", async (lib: string) => { await mkdir(join(lib, "src")); await writeFile(join(lib, ".DS_Store"), "x"); await writeFile(join(lib, "src", "Thumbs.db"), "x"); }, false],
] as const) {
  // Windows has neither these links nor folders closed to their owner.
  test.skipIf(process.platform === "win32" && /link|opened/.test(what))(`remove ${stops ? "stops at" : "accepts"} a submodule folder with only ${what}`, async () => {
    await withLinkedCheckout(async (main, linked) => {
      await writeFile(join(linked, "top.txt"), "top");
      fixtureGit(linked, "add", "top.txt");
      fixtureGit(linked, "update-index", "--add", "--cacheinfo", `160000,${fixtureGit(linked, "rev-parse", "HEAD")},my lib`);
      record(linked);
      await mkdir(join(linked, "my lib"));
      // Another submodule, in order, makes the removal a forced one.
      const library = join(main, "..", "library");
      fixtureGit(main, "init", "--initial-branch=main", library);
      await writeFile(join(library, "a.txt"), "one");
      fixtureGit(library, "add", ".");
      record(library);
      fixtureGit(linked, "-c", "protocol.file.allow=always", "submodule", "add", library, "other");
      record(linked);
      await settle(join(linked, "my lib"));
      // A status leaves out what's inside submodules.
      const dialog = removeDialog(linked, { exec: (program, args, options) => execute(program, args.flatMap(a => a === "status" ? [a, "--ignore-submodules=dirty"] : [a]), options) });
      await dialog.ready;
      await dialog.enter();
      expect(dialog.worktree.error).toContain(stops ? "Couldn't check submodule my lib" : "");
      if (!stops) expect(dialog.worktree.error).toBe("");
      expect(existsSync(linked)).toBe(stops);
      if (/opened/.test(what)) for (const name of [".git", "src"]) await chmod(join(linked, "my lib", name), 0o700).catch(() => {});
    });
  });
}

// What exec keeps of a longer list; two bytes per character.
const keptOutput = `${"\u00e9".repeat(4 * 1024 * 1024 - 1)}x\0`;

test("remove handles a checkout with too many files to list", async () => {
  for (const cutOff of [() => ({ code: 0, stdout: keptOutput, stderr: "" }), () => { throw new Error("hc exec: "); }]) {
    for (const edited of [false, true]) {
      await withLinkedCheckout(async (main, linked) => {
        const library = join(main, "..", "library");
        fixtureGit(main, "init", "--initial-branch=main", library);
        await writeFile(join(library, "a.txt"), "one");
        fixtureGit(library, "add", ".");
        record(library);
        fixtureGit(linked, "-c", "protocol.file.allow=always", "submodule", "add", library, "deep/lib");
        // Git keeps submodules without .gitmodules too.
        fixtureGit(linked, "rm", "-q", "--cached", ".gitmodules");
        await rm(join(linked, ".gitmodules"));
        record(linked);
        if (edited) await writeFile(join(linked, "deep", "lib", "a.txt"), "two");
        const dialog = removeDialog(linked, { exec: async (program, args, options) =>
          args[0] === "ls-files" && args[1] === "-s" ? cutOff() : execute(program, args.flatMap(a => a === "status" ? [a, "--ignore-submodules=dirty"] : [a]), options) });
        await dialog.ready;
        expect(dialog.worktree.error).toBe("");
        expect(dialog.worktree.dirty).toBe(edited);
      });
    }
  }
});

test("an output counts as cut off by its bytes, in any script", () => {
  const { cut } = harness();
  const most = 8 * 1024 * 1024;
  for (const char of ["a", "é", "文", "😀"]) {
    const some = `${char}\0`.repeat(Math.floor((most - 8) / (Buffer.byteLength(char) + 1)));
    const left = most - Buffer.byteLength(some);
    expect(cut(some + "a".repeat(left - 1))).toBe(false);
    expect(cut(some + "a".repeat(left))).toBe(true);
  }
  // Every pair from the second slice on is split between two.
  const pairs = "a" + "😀".repeat(most / 4 - 1);
  expect(cut(pairs + "aa")).toBe(false);
  expect(cut(pairs + "aaa")).toBe(true);
});

test("remove asks for the file list only without a folder list", async () => {
  for (const noTree of [false, true]) {
    await withLinkedCheckout(async (_main, linked) => {
      const asked: string[] = [];
      const dialog = removeDialog(linked, { exec: (program, args, options) => {
        asked.push(args[0]);
        return noTree && args[0] === "ls-tree" ? { code: 128, stdout: "", stderr: "fatal: missing tree" } : execute(program, args, options);
      } });
      await dialog.ready;
      expect(dialog.worktree.error).toBe("");
      expect(asked.filter((a) => a === "ls-files")).toHaveLength(noTree ? 2 : 1); // one is for ignored files
    });
  }
});

test("remove names files git ignores, and counts new files whatever the settings", async () => {
  await withLinkedCheckout(async (_main, linked) => {
    await writeFile(join(linked, ".gitignore"), "*.env\nout/\n");
    fixtureGit(linked, "add", ".");
    record(linked);
    const none = removeDialog(linked);
    await none.ready;
    expect(textOf(none.worktree.render({}).node)).not.toContain("Git ignores");
    await mkdir(join(linked, "out"));
    await writeFile(join(linked, "out", "a.js"), "x");
    await writeFile(join(linked, "secret.env"), "x");
    const dialog = removeDialog(linked);
    await dialog.ready;
    expect(dialog.worktree.dirty).toBe(false);
    expect(textOf(dialog.worktree.render({}).node)).toContain("It has files Git ignores, such as secret.env, out/: they will be deleted.");
    fixtureGit(linked, "config", "status.showUntrackedFiles", "no");
    await writeFile(join(linked, "new.txt"), "x");
    const hidden = removeDialog(linked);
    await hidden.ready;
    expect(hidden.worktree.dirty).toBe(true);
  });
});

// A checked-out submodule at `name`, which git ignores `*.key` in.
async function addSubmodule(main: string, linked: string, name: string) {
  const library = join(main, "..", "library");
  fixtureGit(main, "init", "--initial-branch=main", library);
  await writeFile(join(library, "a.txt"), "one");
  await writeFile(join(library, ".gitignore"), "*.key\n");
  fixtureGit(library, "add", ".");
  record(library);
  fixtureGit(linked, "-c", "protocol.file.allow=always", "submodule", "add", library, name);
  record(linked);
}

test("remove names files git ignores inside submodules", async () => {
  for (const edited of [false, true]) {
    await withLinkedCheckout(async (main, linked) => {
      await addSubmodule(main, linked, "good");
      await writeFile(join(linked, "good", "my.key"), "x");
      if (edited) await writeFile(join(linked, "new.txt"), "x");
      const dialog = removeDialog(linked);
      await dialog.ready;
      expect(dialog.worktree.error).toBe("");
      expect(dialog.worktree.dirty).toBe(edited);
      expect(textOf(dialog.worktree.render({}).node)).toContain("such as good/my.key:");
    });
  }
});

test("remove stops once at a file git ignores that came after the dialog opened", async () => {
  for (const folder of ["", "good"]) {
    await withLinkedCheckout(async (main, linked) => {
      await addSubmodule(main, linked, "good");
      await writeFile(join(linked, ".gitignore"), "*.key\n");
      fixtureGit(linked, "add", ".gitignore");
      record(linked);
      await writeFile(join(linked, "old.key"), "x");
      const dialog = removeDialog(linked);
      await dialog.ready;
      await writeFile(join(linked, folder, "late.key"), "x");
      await dialog.enter();
      expect(dialog.worktree.error).toContain("It changed since this opened");
      expect(textOf(dialog.worktree.render({}).node)).toContain("late.key");
      expect(existsSync(linked)).toBe(true);
      await dialog.enter();
      expect(dialog.worktree.error).toBe("");
      expect(existsSync(linked)).toBe(false);
    });
  }
});

test("remove stops at a submodule whose settings name another folder", async () => {
  await withLinkedCheckout(async (main, linked) => {
    await addSubmodule(main, linked, "good");
    const other = join(main, "..", "other");
    await mkdir(other);
    for (const file of ["a.txt", ".gitignore"]) await writeFile(join(other, file), await readFile(join(linked, "good", file)));
    fixtureGit(join(linked, "good"), "config", "core.worktree", other);
    await writeFile(join(linked, "good", "a.txt"), "two");
    const exec: typeof execute = (command, args, options) => execute(command, args.flatMap(a => a === "status" ? [a, "--ignore-submodules=dirty"] : [a]), options);
    const dialog = removeDialog(linked, { exec });
    await dialog.ready;
    await dialog.enter();
    expect(dialog.worktree.error).toContain("Couldn't check submodule good");
    expect(existsSync(linked)).toBe(true);
  });
});

test("remove stops when .gitmodules can't be read", async () => {
  await withLinkedCheckout(async (_main, linked) => {
    await writeFile(join(linked, ".gitmodules"), "<<<<<<< HEAD\n");
    fixtureGit(linked, "add", ".");
    record(linked);
    const dialog = removeDialog(linked);
    await dialog.ready;
    await dialog.enter();
    expect(dialog.worktree.error).toContain(".gitmodules");
    expect(existsSync(linked)).toBe(true);
  });
});

test("remove stops when a list of folders or submodules was cut off", async () => {
  for (const [command, message] of [["ls-tree", "too many files"], ["--get-regexp", "too many submodules"]]) {
    await withLinkedCheckout(async (_main, linked) => {
      const dialog = removeDialog(linked, {
        exec: async (program, args, options) => args.includes(command) || (command === "ls-tree" && args[0] === "ls-files") ? { code: 0, stdout: keptOutput, stderr: "" } : execute(program, args, options),
      });
      await dialog.ready;
      await dialog.enter();
      expect(dialog.worktree.error).toContain(message);
      expect(existsSync(linked)).toBe(true);
    });
  }
});

test("remove warns about new changes and waits for the space's terminal before running Git", async () => {
  await withLinkedCheckout(async (main, linked) => {
    let state = "live";
    const dialog = removeDialog(linked, {
      terminals: () => [{ address: "t1", state }, { address: "t2", state: "live" }],
      sleep: async () => {
        expect(dialog.closedSpaces).toEqual([{ id: "target", checkoutPresent: true }]);
        expect(existsSync(linked)).toBe(true);
        state = "finished";
      },
      exec: (command, args, options) => {
        if (args[0] === "worktree" && args[1] === "remove") expect(state).toBe("finished");
        return execute(command, args, options);
      },
    });
    await dialog.ready;
    await writeFile(join(linked, "untracked.txt"), "uncommitted");
    await dialog.enter();
    expect(textOf(dialog.worktree.render({}).node)).toContain("It has uncommitted changes");
    expect(dialog.closedSpaces).toEqual([]);
    expect(existsSync(join(linked, "untracked.txt"))).toBe(true);

    await dialog.enter();
    expect(dialog.closedSpaces).toEqual([{ id: "target", checkoutPresent: true }]);
    expect(dialog.closedOverlays).toEqual(["dialog"]);
    expect(existsSync(linked)).toBe(false);
    expect(fixtureGit(main, "branch", "--list", "linked")).toBe("linked");
  });
});
