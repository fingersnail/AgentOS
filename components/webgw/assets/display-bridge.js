// Loaded by a display package in its sandbox. Only the parent speaks WebSocket.
(() => {
  "use strict";
  const channel = "agent-os.display.v1";
  let nextId = 1;
  const pending = new Map();

  function request(command) {
    if (window.parent === window) return Promise.reject(new Error("Open this page in the display pane"));
    const id = nextId++;
    return new Promise((resolve, reject) => {
      pending.set(id, { resolve, reject });
      try {
        window.parent.postMessage({ channel, id, command }, "*");
      } catch (error) {
        pending.delete(id);
        reject(error);
      }
    });
  }

  window.addEventListener("message", (event) => {
    const result = event.data;
    if (event.source !== window.parent || result?.channel !== channel || !pending.has(result.id)) return;
    const { resolve, reject } = pending.get(result.id);
    pending.delete(result.id);
    if (result.ok) resolve(result.values);
    else reject(new Error(result.reason));
  });

  window.AgentDisplay = Object.freeze({
    interact: (operation, content) => request({ type: "interact", operation, content }),
    call: (name, args = []) => request({ type: "call", name, arguments: args }),
  });
})();
