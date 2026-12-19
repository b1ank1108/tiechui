---
name: tiechui-visual
description: Show an interactive chart, diagram, report or HTML prototype inside a Tiechui assistant reply.
user-invocable: false
---

Use an inline visual when it makes your answer clearer. This session's output directory is {{directory}}.

Save one complete, self-contained UTF-8 HTML file per visual directly in that directory. Choose a fresh .html or .htm filename for every page so earlier replies keep their original content. Use the session's write_visual tool with file and html when available. With filesystem tools, write to the absolute path in the output directory. Never put a visual in the project.

Keep each file at or below {{kib}} KiB. Use inline scripts, styles and data. Do not use the network, external assets, other local files, parent windows or navigation. Size the content to the available width and let its height follow the content.

Only after the write succeeds, put the following directive on its own line in your assistant reply, outside quotes and code blocks. Replace the file and title with your own values.

::tiechui-visual{file="report.html" title="性能分析报告"}

Use only the file name in the directive. The title is optional. Show at most {{count}} visuals per reply. If you cannot save a page, explain the result in text.
