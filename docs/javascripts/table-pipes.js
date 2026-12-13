// README tables write a pipe in code as `\|` for GitHub; Python-Markdown keeps the backslash.
document$.subscribe(() => {
  for (const code of document.querySelectorAll("td code")) {
    if (code.textContent.includes("\\|")) code.textContent = code.textContent.replaceAll("\\|", "|");
  }
});
