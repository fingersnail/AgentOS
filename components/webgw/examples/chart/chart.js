"use strict";

async function render() {
  const feedback = document.getElementById("feedback");
  const [source, ...values] = await AgentDisplay.call("chart.data");
  document.getElementById("source").textContent = source.value;
  const counts = values.map((item) => Number(item.value));
  const total = counts.reduce((a, b) => a + b, 0);
  const labels = [["letters", "文字"], ["numbers", "数字"], ["other", "其他"]];
  labels.forEach(([category, label], i) => {
    const button = document.createElement("button");
    button.className = "bar";
    button.type = "button";
    button.setAttribute("aria-label", label + "，" + counts[i] + " 个字符");
    const name = document.createElement("span");
    name.textContent = label;
    const track = document.createElement("span");
    track.className = "track";
    const fill = document.createElement("span");
    fill.className = "fill";
    fill.style.width = (total ? 100 * counts[i] / total : 0) + "%";
    track.append(fill);
    const count = document.createElement("span");
    count.className = "count";
    count.textContent = counts[i];
    button.append(name, track, count);
    button.addEventListener("click", async () => {
      try {
        await AgentDisplay.interact("pick", { category });
        feedback.textContent = "已在对话中回应“" + label + "”。";
      } catch (error) { feedback.textContent = error.message; }
    });
    document.getElementById("bars").append(button);
  });
  feedback.textContent = "选择一栏，在对话中查看数量。";
}

render().catch((error) => { document.getElementById("feedback").textContent = error.message; });
