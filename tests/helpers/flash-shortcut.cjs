async function pressFlashShortcut(page, action, decision) {
  // The remote hook can finish before the renderer replaces its submitted
  // request. Wait for both conditions together without moving terminal focus.
  const queue = page.getByLabel('Flash Traffic permission queue').filter({
    has: page.getByLabel('Exact requested action').and(page.getByText(action, { exact: true })),
  });
  const name = decision === 'allow' ? /^Approve once/ : /^Deny/;
  await queue.getByRole('button', { name, disabled: false }).waitFor({ timeout: 15000 });
  await page.keyboard.press(decision === 'allow' ? 'Alt+y' : 'Alt+n');
}

module.exports = { pressFlashShortcut };
