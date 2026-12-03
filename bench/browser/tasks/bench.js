// Served to every task page. A task reports its own success, so scoring needs
// no access to the browser the agent is driving.
// The task this page scores as. Defaults to the filename; a page reached from
// another task's page overrides it, because the verdict belongs to the task.
window.TASK = location.pathname.replace(/^\/|\.html$/g, "");
window.done = function (what) {
  fetch("/done?task=" + encodeURIComponent(TASK) + "&what=" + encodeURIComponent(what || ""));
  document.title = "DONE";
};
