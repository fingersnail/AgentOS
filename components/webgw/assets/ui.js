"use strict";

const byId = (id) => document.getElementById(id);
const historyView = byId("history");
const draft = byId("draft");
const exchanges = new Map();
const pending = new Map();
const channel = "agent-os.display.v1";
let socket, frame, selected, replayDisplay;
let nextRequest = 0;
let nextUpload = 0;
let ready = false;
let sending = false;
// Sent commands, newest last, for Up/Down recall like a shell.
let commands = [], cursor = 0, stash = "";
const calm = matchMedia("(prefers-reduced-motion: reduce)");

function element(tag, className, text) {
  const node = document.createElement(tag);
  node.className = className;
  node.textContent = text;
  return node;
}

function prompt() {
  const node = element("span", "prompt", "");
  node.setAttribute("aria-hidden", "true");
  node.append(element("span", "user", "you@agent-os"), ":", element("span", "path", "~"), "$ ");
  return node;
}

function motd() {
  const node = element("pre", "motd", "");
  node.append(element("b", "", "Agent OS"), " · 门面终端\n输入消息后按 Enter 发送，Shift+Enter 换行，↑/↓ 翻看历史命令。");
  historyView.append(node);
}

// Reveal live text left to right; the full text is in the DOM from the start.
function type(node) {
  const n = [...node.textContent].length;
  if (!n || calm.matches) return;
  node.style.animation = "typing " + Math.min(n * 16, 800) + "ms steps(" + Math.min(n, 60) + ", end)";
}

function resize() {
  draft.style.height = "auto";
  draft.style.height = draft.scrollHeight + "px";
}

function updateSend() {
  byId("send").disabled = !ready || sending || !draft.value.trim();
}

function request(command) {
  if (!ready || socket.readyState !== WebSocket.OPEN) return Promise.reject(new Error("连接已断开"));
  do { nextRequest = (nextRequest + 1) >>> 0; } while (pending.has(nextRequest));
  const key = nextRequest;
  return new Promise((resolve, reject) => {
    try {
      const message = JSON.stringify({ request: key, command });
      if (new TextEncoder().encode(message).length > 65536) throw new Error("消息超过 64 KiB");
      socket.send(message);
      pending.set(key, { resolve, reject });
    } catch (error) {
      reject(error);
    }
  });
}

function report(error) { byId("notice").textContent = error.message; }
function sameVersion(a, b) { return a?.id === b?.id && a?.version === b?.version; }

function setDisplay(link) {
  if (frame && sameVersion(selected, link?.revision)) return;
  frame?.remove();
  frame = null;
  selected = link?.revision;
  byId("empty").hidden = Boolean(link);
  byId("close-display").hidden = !link;
  byId("version").textContent = link ? "v" + selected.version : "";
  byId("display-title").textContent = link ? "展示 — " + link.title : "展示";
  if (!link) return;
  frame = document.createElement("iframe");
  // Package HTML can paint controls while a blocking script still loads.
  // Expose this revision after its scripts have installed their handlers.
  frame.hidden = true;
  frame.addEventListener("load", event => { event.currentTarget.hidden = false; }, { once: true });
  frame.title = link.title;
  frame.setAttribute("sandbox", "allow-scripts");
  frame.referrerPolicy = "no-referrer";
  frame.src = "/display/" + encodeURIComponent(selected.id) + "/" + encodeURIComponent(selected.version) + "/index.html";
  byId("stage").append(frame);
}

function original(event) {
  if (exchanges.has(event.message)) return;
  const row = element("article", "exchange", "");
  row.dataset.message = event.message;
  const command = element("p", "command", "");
  command.append(prompt(), element("span", "original", event.text));
  row.append(command);
  if (commands[commands.length - 1] !== event.text) {
    const atEnd = cursor === commands.length;
    commands.push(event.text);
    if (atEnd) cursor = commands.length;
  }
  const response = element("div", "response", "");
  const downloads = element("div", "files", "");
  row.append(response, downloads);
  historyView.append(row);
  exchanges.set(event.message, { response, downloads, outputs: new Map(), replied: false });
}

async function downloadFile(message, path) {
  const chunks = [];
  let offset = 0, length, input;
  do {
    const [size, data, assignment] = await request({ type: "export", message, path, offset });
    const total = Number(size.value);
    if (size.kind !== "u64" || !Number.isSafeInteger(total) || total < offset ||
        data.kind !== "bytes" || assignment.kind !== "object" ||
        (input !== undefined && (input !== assignment.value || length !== total))) {
      throw new Error("交付文件已变化，请重新下载");
    }
    input = assignment.value;
    length = total;
    const bytes = Uint8Array.from(data.value);
    if (bytes.length > total - offset || (!bytes.length && offset < total)) throw new Error("文件数据不完整");
    chunks.push(bytes);
    offset += bytes.length;
  } while (offset < length);
  const url = URL.createObjectURL(new Blob(chunks));
  const link = document.createElement("a");
  link.download = path.split("/").pop();
  link.href = url;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

async function showFiles(message, exchange) {
  let entries;
  try { entries = await request({ type: "files", message, metadata: true }); }
  catch { return; } // Older conversations and text-only gateways have no file list.
  exchange.downloads.replaceChildren();
  for (const entry of entries) {
    if (entry.kind !== "text") continue;
    const {path, kind, mode} = JSON.parse(entry.value);
    const permissions = Number.isInteger(mode) ? mode.toString(8).padStart(3, "0") : "";
    if (kind === "directory") {
      exchange.downloads.append(element("span", "directory", path + "/ " + permissions));
      continue;
    }
    const button = element("button", "download", "下载 " + path);
    if (permissions) button.title = "权限 " + permissions;
    button.type = "button";
    button.addEventListener("click", () => downloadFile(message, path).catch(report));
    exchange.downloads.append(button);
  }
}

function projection(event) {
  const exchange = exchanges.get(event.message);
  if (!exchange) throw new Error("进度缺少对应的原消息");
  let previous = exchange.outputs.get(event.output.id);
  const version = BigInt(event.output.version);
  if (previous && previous.version >= version) return;
  if (!previous) {
    if (!exchange.outputs.size) exchange.response.append(element("p", "speaker", "门面"));
    previous = { block: element("div", "output", "") };
    previous.block.dataset.output = event.output.id;
    exchange.outputs.set(event.output.id, previous);
    exchange.response.append(previous.block);
  }
  previous.version = version;
  previous.block.dataset.version = event.output.version;
  const line = element("div", event.kind, event.text);
  if (ready) type(line);
  previous.block.replaceChildren(line);
  if (event.kind === "reply") {
    exchange.replied = true;
    if (ready) void showFiles(event.message, exchange);
  }
  for (const link of event.displays) {
    const button = element("button", "open-display", link.title + " · v" + link.revision.version + " ↗");
    button.type = "button";
    button.addEventListener("click", () => request({ type: "open", display: link.revision }).catch(report));
    previous.block.append(button);
  }
}

function receive(event) {
  switch (event.type) {
    case "original":
    case "projection": {
      const atEnd = historyView.scrollHeight - historyView.scrollTop - historyView.clientHeight < 48;
      if (event.type === "original") original(event);
      else projection(event);
      if (atEnd) historyView.scrollTop = historyView.scrollHeight;
      break;
    }
    case "current":
      if (ready) setDisplay(event.display);
      else replayDisplay = event.display;
      break;
    case "ready":
      ready = true;
      byId("connection").textContent = "已连接";
      byId("connection").dataset.ready = "true";
      updateSend();
      setDisplay(replayDisplay);
      replayDisplay = null;
      for (const [message, exchange] of exchanges) {
        if (exchange.replied) void showFiles(message, exchange);
      }
      break;
    case "result":
    case "error": {
      const waiter = pending.get(event.request);
      if (waiter) {
        pending.delete(event.request);
        if (event.type === "result") waiter.resolve(event.values);
        else waiter.reject(new Error(event.reason));
      } else if (event.request === null && event.type === "error") report(new Error(event.reason));
      break;
    }
  }
}

function connect() {
  const url = new URL("/ws/v1", location.href);
  url.protocol = location.protocol === "https:" ? "wss:" : "ws:";
  socket = new WebSocket(url);
  socket.onopen = () => {
    historyView.replaceChildren();
    motd();
    exchanges.clear();
    commands = [];
    cursor = 0;
    replayDisplay = null;
    setDisplay(null);
  };
  socket.onmessage = ({ data }) => {
    try { receive(JSON.parse(data)); } catch (error) { report(error); }
  };
  socket.onclose = () => {
    ready = false;
    updateSend();
    byId("connection").textContent = "正在重连";
    byId("connection").dataset.ready = "false";
    for (const waiter of pending.values()) waiter.reject(new Error("连接已断开，请核对对话记录"));
    pending.clear();
    setTimeout(connect, 1500);
  };
}

// Bind each bridge call to the window that made it and the revision it saw.
window.addEventListener("message", async (event) => {
  const source = event.source;
  const seen = selected;
  const data = event.data;
  if (!frame || source !== frame.contentWindow || event.origin !== "null" || data?.channel !== channel) return;
  if (!Number.isSafeInteger(data.id) || data.id < 1) return;
  const reply = { channel, id: data.id };
  try {
    const cmd = data.command;
    let command;
    if (cmd?.type === "interact") command = { type: "interact", display: seen, operation: cmd.operation, content: cmd.content };
    else if (cmd?.type === "call") command = { type: "call", display: seen, name: cmd.name, arguments: cmd.arguments };
    else throw new Error("展示请求类型无效");
    reply.values = await request(command);
    reply.ok = true;
  } catch (error) {
    reply.ok = false;
    reply.reason = error.message;
  }
  if (source === frame?.contentWindow && sameVersion(seen, selected)) source.postMessage(reply, "*");
});

byId("close-display").addEventListener("click", () => request({ type: "close" }).catch(report));
const pickers = [byId("attachments"), byId("attachment-directory")];
function updateAttachments() {
  const count = pickers.reduce((n, picker) => n + picker.files.length, 0);
  byId("attachment-count").textContent = count ? "附件（" + count + "）" : "附件";
}
for (const picker of pickers) picker.addEventListener("change", updateAttachments);
async function sendMessage(text, files) {
  if (!files.length) return request({type: "message", text});
  const connection = socket;
  const {sendAttachmentChunks, inlineEnvelope} = await import("./attachments.mjs");
  const send = command => {
    if (connection !== socket) throw new Error("上传连接已断开");
    return request(command);
  };
  const named = files.map(blob => ({path: blob.webkitRelativePath || blob.name, blob}));
  if (files.reduce((n, f) => n + f.size, 0) <= 32768) {
    const attachments = await Promise.all(named.map(async ({path, blob}) => ({
      path, bytes: Array.from(new Uint8Array(await blob.arrayBuffer())),
    })));
    if (inlineEnvelope(0xffffffff, text, attachments))
      return send({type: "message", text, attachments});
  }
  const id = nextUpload = (nextUpload + 1) >>> 0;
  try {
    await sendAttachmentChunks(id, named, send);
    return await send({type: "message", text, upload: {id, files: files.length}});
  } catch (error) {
    if (connection === socket && ready) await request({type: "discard_upload", upload: id}).catch(() => {});
    throw error;
  }
}

byId("composer").addEventListener("submit", async (event) => {
  event.preventDefault();
  if (byId("send").disabled) return;
  const text = draft.value;
  sending = true;
  updateSend();
  byId("notice").textContent = "";
  try {
    for (const picker of pickers) picker.disabled = true;
    const files = pickers.flatMap(picker => [...picker.files]);
    await sendMessage(text, files);
    for (const picker of pickers) picker.value = "";
    updateAttachments();
    if (draft.value === text) draft.value = "";
    cursor = commands.length;
    stash = "";
    resize();
    historyView.scrollTop = historyView.scrollHeight;
  } catch (error) { report(error); }
  finally {
    for (const picker of pickers) picker.disabled = false;
    sending = false;
    updateSend();
  }
});
draft.addEventListener("input", () => { resize(); updateSend(); });
draft.addEventListener("keydown", (event) => {
  if (event.isComposing || event.keyCode === 229) return;
  if (event.key === "Enter" && !event.shiftKey) {
    event.preventDefault();
    byId("composer").requestSubmit();
    return;
  }
  const up = event.key === "ArrowUp";
  if (!up && event.key !== "ArrowDown" || event.shiftKey || event.altKey || event.ctrlKey || event.metaKey) return;
  // Inside a multi-line draft the arrows move between lines first.
  if (up ? draft.value.slice(0, draft.selectionStart).includes("\n")
         : draft.value.slice(draft.selectionEnd).includes("\n")) return;
  const next = cursor + (up ? -1 : 1);
  if (next < 0 || next > commands.length) return;
  event.preventDefault();
  if (cursor === commands.length) stash = draft.value;
  cursor = next;
  draft.value = cursor === commands.length ? stash : commands[cursor];
  draft.setSelectionRange(draft.value.length, draft.value.length);
  resize();
  updateSend();
});
// Clicking the terminal focuses the prompt, unless the user is selecting text or using a control.
historyView.addEventListener("click", (event) => {
  if (!getSelection().isCollapsed || event.target.closest("button, a, summary, input")) return;
  draft.focus({ preventScroll: true });
});
motd();
connect();
draft.focus();
