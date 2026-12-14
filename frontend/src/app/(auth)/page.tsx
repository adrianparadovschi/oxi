"use client";

import { useEffect, useMemo } from "react";
import { AnimatePresence, motion } from "framer-motion";
import { ThreePanelLayout } from "@/components/shared/ThreePanelLayout";
import { NavRail } from "@/components/shared/NavRail";
import { FolderTree } from "@/components/mail/FolderTree";
import { MessageList } from "@/components/mail/MessageList";
import { ReadingPane } from "@/components/mail/ReadingPane";
import { CalendarPanel } from "@/components/calendar/CalendarPanel";
import { ContactsPanel } from "@/components/contacts/ContactsPanel";
import { SettingsPanel } from "@/components/settings/SettingsPanel";
import { useUiStore } from "@/stores/useUiStore";
import { useAuthStore } from "@/stores/useAuthStore";
import type { UiState } from "@/stores/useUiStore";
import { useKeyboardShortcuts } from "@/hooks/useKeyboardShortcuts";
import { useWebSocket } from "@/hooks/useWebSocket";
import { useNotifications } from "@/hooks/useNotifications";
import { WsContext } from "@/lib/ws-context";
import { NotificationBanner } from "@/components/shared/NotificationBanner";
import { KeyboardShortcuts } from "@/components/shared/KeyboardShortcuts";
import { CommandPalette } from "@/components/shared/CommandPalette";
import { PreferencesLoader } from "@/components/PreferencesLoader";

export default function MailPage() {
  const viewMode = useUiStore((s: UiState) => s.viewMode);
  const effectiveAnimationMode = useUiStore((s: UiState) => s.effectiveAnimationMode);
  const setActiveFolder = useUiStore((s) => s.setActiveFolder);
  const selectMessage = useUiStore((s) => s.selectMessage);
  useKeyboardShortcuts();
  const { showBanner, requestPermission, dismissBanner, handleEvent } = useNotifications();
  const { status: wsStatus, failCount: wsFailCount } = useWebSocket(handleEvent);

  // Deep link: /?folder=X&uid=Y opens that message directly. Used by the
  // mail-rag UI, whose SSO links land here after redeeming a ticket.
  // `account=` activates the mailbox the link belongs to — the visitor may
  // have another account active in this browser, under which folder/uid
  // would not resolve.
  useEffect(() => {
    const params = new URLSearchParams(window.location.search);
    const account = params.get("account");
    if (account) {
      const auth = useAuthStore.getState();
      if (auth.activeAccountId !== account && auth.accounts.some((a) => a.id === account)) {
        auth.setActiveAccount(account);
      }
    }
    const folder = params.get("folder");
    if (!folder) return;
    setActiveFolder(folder);
    const uid = Number(params.get("uid"));
    if (Number.isFinite(uid) && uid > 0) selectMessage(uid);
  }, [setActiveFolder, selectMessage]);

  const wsContextValue = useMemo(
    () => ({ status: wsStatus, failCount: wsFailCount }),
    [wsStatus, wsFailCount],
  );

  const shouldAnimateViews = effectiveAnimationMode !== "off";

  let viewContent: React.ReactNode;
  if (viewMode === "contacts") {
    viewContent = (
      <div className="flex h-full min-h-0 w-full overflow-hidden">
        <ContactsPanel />
      </div>
    );
  } else if (viewMode === "calendar") {
    viewContent = (
      <div className="flex h-full min-h-0 w-full overflow-hidden">
        <CalendarPanel />
      </div>
    );
  } else if (viewMode === "settings") {
    viewContent = (
      <div className="flex h-full min-h-0 w-full overflow-hidden">
        <SettingsPanel />
      </div>
    );
  } else {
    viewContent = (
      <ThreePanelLayout
        sidebar={<FolderTree />}
        messageList={<MessageList />}
        readingPane={<ReadingPane />}
      />
    );
  }

  const content = shouldAnimateViews ? (
    <AnimatePresence mode="sync" initial={false}>
      <motion.div
        key={viewMode}
        data-testid={`mail-view-transition-${viewMode}`}
        className="absolute inset-0"
        initial={{ opacity: 0, x: 6 }}
        animate={{ opacity: 1, x: 0, transition: { duration: 0.18, ease: [0.2, 0, 0, 1] as const } }}
        exit={{ opacity: 0, x: -4, transition: { duration: 0.12, ease: [0.2, 0, 0, 1] as const } }}
      >
        {viewContent}
      </motion.div>
    </AnimatePresence>
  ) : (
    <div data-testid={`mail-view-static-${viewMode}`} className="h-full min-h-0">
      {viewContent}
    </div>
  );

  return (
    <WsContext.Provider value={wsContextValue}>
      <PreferencesLoader />
      <div className="flex h-dvh w-full flex-col overflow-hidden">
        {showBanner && <NotificationBanner onEnable={requestPermission} onDismiss={dismissBanner} />}
        <div className="flex min-h-0 flex-1 flex-col md:flex-row">
          <NavRail />
          <div className="relative min-h-0 min-w-0 flex-1">{content}</div>
        </div>
      </div>
      <KeyboardShortcuts />
      <CommandPalette />
    </WsContext.Provider>
  );
}
