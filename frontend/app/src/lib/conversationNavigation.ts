export const CONVERSATIONS_PANEL_ID = 'conversation-navigation'

export function openConversationNavigation() {
  document.querySelector<HTMLButtonElement>(`button[aria-controls="${CONVERSATIONS_PANEL_ID}"]`)?.click()
}
