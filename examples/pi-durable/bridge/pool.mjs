import { performance } from "node:perf_hooks";

// A single empty, private sandbox. The trusted broker checks the actual Fabric
// grant and provider stop before calling claim. Never return a slot to the pool.
export class Pool {
  #job;
  #runner;
  #scope;
  #provider;
  #create;
  #ttl;
  #deadline = Infinity;
  #timer;
  #ready;
  #resource;
  #reserved = false;
  #closing;

  constructor({ create, ttlMs = 90_000, scope, provider, job, runner }) {
    if (
      typeof create !== "function" ||
      !Number.isSafeInteger(ttlMs) ||
      ttlMs < 1 ||
      ttlMs > 2_147_483_647 ||
      ![scope, provider, job, runner].every(
        (s) => typeof s === "string" && s.trim(),
      )
    ) {
      throw Error("Invalid sandbox configuration");
    }
    this.#job = job;
    this.#runner = runner;
    this.#create = create;
    this.#ttl = ttlMs;
    this.#scope = scope;
    this.#provider = provider;
  }

  #check() {
    if (this.#closing) throw Error("Sandbox closed");
    if (performance.now() >= this.#deadline) {
      this.#expire();
      throw Error("Sandbox expired");
    }
  }

  #expire() {
    // Keep cleanup failures observable through the caller's final close().
    void this.close().catch(() => {});
  }

  async prepare() {
    this.#check();
    if (!this.#ready) {
      this.#deadline = performance.now() + this.#ttl;
      this.#timer = setTimeout(() => this.#expire(), this.#ttl);
      const pending = Promise.withResolvers();
      this.#ready = pending.promise;
      // Publish the single-flight barrier before invoking user code.
      const create = this.#create;
      this.#create = undefined;
      try {
        const resource = await create();
        if (typeof resource?.cleanup !== "function") throw Error();
        this.#resource = resource;
        pending.resolve();
      } catch {
        clearTimeout(this.#timer);
        pending.reject(Error("Sandbox creation unconfirmed"));
      }
    }
    await this.#ready;
    this.#check();
  }

  async claim(grant) {
    if (
      grant?.scope !== this.#scope ||
      grant.provider !== this.#provider ||
      grant.job !== this.#job ||
      grant.runner !== this.#runner ||
      grant.sourceGone !== true ||
      grant.generation !== 2
    ) {
      throw Error("Sandbox grant rejected");
    }
    this.#check();
    if (this.#reserved) throw Error("Sandbox already reserved");
    this.#reserved = true;
    await this.prepare();
    this.#check();
    clearTimeout(this.#timer);
    this.#deadline = Infinity;
    return this.#resource;
  }

  // The broker must finish its work before closing an active lease.
  close() {
    clearTimeout(this.#timer);
    return (this.#closing ??= this.#dispose());
  }

  async #dispose() {
    await this.#ready;
    const resource = this.#resource;
    this.#resource = undefined;
    if (resource) {
      try {
        const deletion = await resource.cleanup();
        if (deletion?.removed !== true) throw Error();
        if ("retainedBytes" in deletion)
          return { removed: true, retainedBytes: deletion.retainedBytes };
      } catch {
        throw Error("Sandbox cleanup unconfirmed");
      }
    }
    return { removed: true };
  }
}
