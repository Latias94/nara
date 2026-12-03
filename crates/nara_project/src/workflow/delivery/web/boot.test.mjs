import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { createContext, SourceTextModule } from "node:vm";

const source = await readFile(new URL("./boot.js", import.meta.url), "utf8");

for (const fatal of [false, true]) {
  test(fatal ? "fatal startup skips afterInit" : "successful startup runs afterInit", async () => {
    const calls = [];
    const status = { dataset: {}, hidden: true, setAttribute() {} };
    const context = createContext({
      calls,
      fatal,
      document: {
        getElementById: () => status,
        querySelector: () => ({ content: "./hook.js" }),
      },
      window: { addEventListener() {} },
      navigator: { gpu: {} },
      fetch: async () => ({ ok: true, arrayBuffer: async () => new ArrayBuffer(0) }),
    });
    const modules = {
      "./hook.js": `
        export async function beforeInit(boot) {
          await Promise.resolve();
          boot.plugins.ready = true;
          calls.push("beforeInit");
        }
        export async function afterInit({ wasm }) { calls.push(wasm.result); }
      `,
      "./game.js": `
        calls.push("import game");
        export default async function init() {
          if (!globalThis.__nara_boot.plugins.ready) throw new Error("beforeInit is pending");
          calls.push("init game");
          if (fatal) globalThis.__nara_on_error(new Error("fatal startup"));
          return { result: "afterInit" };
        }
      `,
    };
    const rejectStaticImport = (specifier) => { throw new Error(`Unexpected import ${specifier}`); };
    const boot = new SourceTextModule(source, {
      context,
      async importModuleDynamically(specifier) {
        const dependency = new SourceTextModule(modules[specifier], { context });
        await dependency.link(rejectStaticImport);
        await dependency.evaluate();
        return dependency;
      },
    });
    await boot.link(rejectStaticImport);
    await boot.evaluate();

    const expected = ["beforeInit", "import game", "init game"];
    if (fatal) {
      assert.equal(status.dataset.state, "error");
      assert.equal(status.textContent, "fatal startup");
    } else {
      expected.push("afterInit");
      assert.equal(status.dataset.state, undefined);
    }
    assert.deepEqual(calls, expected);
  });
}
