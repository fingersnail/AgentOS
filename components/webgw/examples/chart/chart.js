"use strict";

async function render() {
  const feedback = document.getElementById("feedback");
  const [source, ...values] = await AgentDisplay.call("chart.data");
  document.getElementById("source").textContent = source.value;
  const counts = values.map((item) => Number(item.value));
  const total = counts.reduce((a, b) => a + b, 0);
  const labels = [["letters", "Letters"], ["numbers", "Numbers"], ["other", "Other"]];
  labels.forEach(([category, label], i) => {
    const button = document.createElement("button");
    button.className = "bar";
    button.type = "button";
    button.setAttribute("aria-label", label + ", " + counts[i] + " characters");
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
        feedback.textContent = "Sent to the conversation: " + label + ".";
      } catch (error) { feedback.textContent = error.message; }
    });
    document.getElementById("bars").append(button);
  });
  feedback.textContent = "Select a column to view the count in the conversation.";
}

render().catch((error) => { document.getElementById("feedback").textContent = error.message; });
