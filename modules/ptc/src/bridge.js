(send, log, storeOps) => {
  const pending = new Map();
  const assertKey = key => {
    if (typeof key !== "string") {
      throw new TypeError("Store key must be a string");
    }
  };
  return {
    tools: new Proxy(Object.create(null), {
      get(_, name) {
        if (typeof name !== "string" || name === "then") return undefined;
        return (args = {}) => new Promise((resolve, reject) => {
          let serialized, error = "";
          try {
            serialized = JSON.stringify(args);
            if (serialized === undefined) throw new Error("Tool arguments must be JSON");
          } catch (e) { error = String(e); }
          const index = send(name, serialized ?? "null", error);
          pending.set(index, { resolve, reject, error: new Error() });
        });
      }
    }),
    console: { log: (...args) => log(args.map(value =>
      typeof value === "string" ? value : JSON.stringify(value) ?? String(value)
    ).join(" ")) },
    store(key, value) {
      assertKey(key);
      let serialized;
      try {
        serialized = JSON.stringify(value);
      } catch (e) {
        throw new Error(`Store value must be JSON-serializable: ${e && e.message ? e.message : e}`);
      }
      if (serialized === undefined) {
        throw new Error("Store value must be JSON-serializable");
      }
      storeOps.set(key, serialized);
    },
    load(key) {
      assertKey(key);
      const raw = storeOps.get(key);
      return raw === undefined ? undefined : JSON.parse(raw);
    },
    storeKeys() {
      return storeOps.keys();
    },
    storeDelete(key) {
      assertKey(key);
      return storeOps.del(key);
    },
    deliver(index, name, payload, failed, structured) {
      const entry = pending.get(index);
      if (!entry) return;
      pending.delete(index);
      if (failed) {
        entry.error.message = payload;
        entry.error.tool = name;
        entry.reject(entry.error);
      } else entry.resolve(structured ? JSON.parse(payload) : payload);
    },
    serialize: value => value === undefined ? undefined :
      typeof value === "string" ? value : JSON.stringify(value, null, 2)
  };
}
