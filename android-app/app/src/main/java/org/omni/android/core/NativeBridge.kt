package org.omni.android.core

/** Raw C ABI. Null signals success only for the mesh commands below. */
internal object NativeBridge {
    init {
        System.loadLibrary("omni_ffi")
        System.loadLibrary("omni_jni")
    }

    external fun open(key: ByteArray, config: ByteArray): Long
    external fun close(handle: Long)
    external fun updateCheck(request: ByteArray): ByteArray
    external fun updateFetch(request: ByteArray): ByteArray
    external fun updateProgress(): Long
    external fun updateStop()
    external fun notifications(handle: Long, request: ByteArray): ByteArray
    external fun findByOmniId(handle: Long, request: ByteArray): ByteArray
    external fun updateProfile(handle: Long, request: ByteArray): ByteArray
    external fun readMediaFile(handle: Long, request: ByteArray): ByteArray
    external fun gate(handle: Long): ByteArray
    external fun profiles(handle: Long): ByteArray
    external fun unlock(handle: Long, request: ByteArray): ByteArray
    external fun prepareSignOut(handle: Long): ByteArray
    external fun confirmSignOut(handle: Long, request: ByteArray): ByteArray
    external fun prepareDelete(handle: Long): ByteArray
    external fun confirmDelete(handle: Long, request: ByteArray): ByteArray
    external fun exportBackup(handle: Long, request: ByteArray): ByteArray
    external fun recoveryPhrase(handle: Long): ByteArray
    external fun groups(handle: Long): ByteArray
    external fun groupInvites(handle: Long): ByteArray
    external fun createGroup(handle: Long, request: ByteArray): ByteArray
    external fun inviteToGroup(handle: Long, request: ByteArray): ByteArray
    external fun groupMembers(handle: Long, request: ByteArray): ByteArray
    external fun groupMessages(handle: Long, request: ByteArray): ByteArray
    external fun sendGroupText(handle: Long, request: ByteArray): ByteArray
    external fun acceptGroup(handle: Long, request: ByteArray): ByteArray
    external fun declineGroup(handle: Long, request: ByteArray): ByteArray
    external fun leaveGroup(handle: Long, request: ByteArray): ByteArray
    external fun deleteGroup(handle: Long, request: ByteArray): ByteArray
    external fun removeMember(handle: Long, request: ByteArray): ByteArray
    external fun renameGroup(handle: Long, request: ByteArray): ByteArray
    external fun setGroupAdmin(handle: Long, request: ByteArray): ByteArray
    external fun setNewcomerHistory(handle: Long, request: ByteArray): ByteArray
    external fun sentGroupInvites(handle: Long, request: ByteArray): ByteArray
    external fun cancelGroupInvite(handle: Long, request: ByteArray): ByteArray
    external fun ownDevices(handle: Long): ByteArray
    external fun acknowledgeDevices(handle: Long): ByteArray
    external fun hideRevokedDevices(handle: Long, request: ByteArray): ByteArray
    external fun revokeDevice(handle: Long, request: ByteArray): ByteArray
    external fun moveAccountKey(handle: Long, request: ByteArray): ByteArray
    external fun couriers(handle: Long): ByteArray
    external fun addCourier(handle: Long, url: ByteArray): ByteArray?
    external fun removeCourier(handle: Long, id: Long): ByteArray?
    external fun setCourierMode(handle: Long, id: Long, mode: ByteArray): ByteArray?
    external fun nodes(handle: Long): ByteArray
    external fun addNode(handle: Long, endpoint: ByteArray, label: ByteArray): ByteArray
    external fun removeNode(handle: Long, id: Long): ByteArray?
    external fun shareNode(handle: Long, id: Long, shared: Boolean): ByteArray?
    external fun importRelays(handle: Long, token: ByteArray): ByteArray
    external fun searchRelays(handle: Long): ByteArray
    external fun pinnedRelay(handle: Long): ByteArray
    external fun pinRelay(handle: Long, request: ByteArray): ByteArray
    external fun unpinRelay(handle: Long): ByteArray
    external fun queueDiagnostics(handle: Long): ByteArray
    external fun setPassword(handle: Long, request: ByteArray): ByteArray
    external fun passwordSummary(handle: Long, request: ByteArray): ByteArray
    external fun revealWithPassword(handle: Long, request: ByteArray): ByteArray
    external fun resetPassword(handle: Long, request: ByteArray): ByteArray
    external fun discoverMode(handle: Long): ByteArray
    external fun setDiscoverMode(handle: Long, request: ByteArray): ByteArray
    external fun nameFindable(handle: Long): ByteArray
    external fun setNameFindable(handle: Long, request: ByteArray): ByteArray
    external fun searchByName(handle: Long, request: ByteArray): ByteArray
    external fun inspectBackup(request: ByteArray): ByteArray
    external fun importBackup(config: ByteArray, request: ByteArray): ByteArray
    external fun waitNotes(revision: Long, timeout: Int): Long
    /** Blocks until something shown changed after [revision], or [timeout] ms pass; the revision now. */
    external fun waitData(revision: Long, timeout: Int): Long
    external fun background(background: Boolean)
    external fun networkMoved()
    external fun adapters(snapshot: ByteArray): Boolean
    external fun networkAdapters(handle: Long): ByteArray
    external fun linkCost(cost: ByteArray): Boolean
    external fun traceFile(path: ByteArray)
    external fun trace(category: ByteArray, message: ByteArray)
    external fun courierToken(): ByteArray
    external fun startCourier(token: ByteArray): Int
    external fun courierPort(port: Int)
    external fun profile(handle: Long): ByteArray
    external fun omniId(handle: Long): ByteArray
    external fun restore(handle: Long, request: ByteArray): ByteArray
    external fun prepare(handle: Long): ByteArray
    external fun react(handle: Long, request: ByteArray): ByteArray
    external fun privacy(handle: Long, mode: ByteArray): ByteArray?
    external fun getPrivacy(handle: Long): ByteArray
    external fun connectionState(handle: Long): ByteArray
    external fun startMesh(handle: Long): ByteArray?
    external fun stopMesh(handle: Long): ByteArray?
    external fun invite(handle: Long): ByteArray
    external fun acceptInvite(handle: Long, token: ByteArray): ByteArray?
    external fun contacts(handle: Long): ByteArray
    external fun card(handle: Long, request: ByteArray): ByteArray
    external fun rename(handle: Long, request: ByteArray): ByteArray
    external fun block(handle: Long, request: ByteArray): ByteArray
    external fun forget(handle: Long, request: ByteArray): ByteArray
    external fun verification(handle: Long, request: ByteArray): ByteArray
    external fun myVerification(handle: Long): ByteArray
    external fun confirmVerification(handle: Long, request: ByteArray): ByteArray
    external fun messageActions(handle: Long, request: ByteArray): ByteArray
    external fun pin(handle: Long, request: ByteArray): ByteArray
    external fun deleteMessage(handle: Long, request: ByteArray): ByteArray
    external fun approve(handle: Long, request: ByteArray): ByteArray
    external fun decline(handle: Long, request: ByteArray): ByteArray
    external fun startChat(handle: Long, request: ByteArray): ByteArray
    external fun chats(handle: Long): ByteArray
    external fun messages(handle: Long, request: ByteArray): ByteArray
    external fun summary(handle: Long, request: ByteArray): ByteArray
    external fun send(handle: Long, request: ByteArray): ByteArray
    external fun stageFile(handle: Long, request: ByteArray, fd: Int): ByteArray
    external fun exportFile(handle: Long, request: ByteArray, fd: Int): ByteArray
    external fun sendFile(handle: Long, request: ByteArray): ByteArray
    external fun sendFiles(handle: Long, request: ByteArray): ByteArray
    external fun sendGroupFile(handle: Long, request: ByteArray): ByteArray
    external fun sendGroupFiles(handle: Long, request: ByteArray): ByteArray
    external fun fetchShown(handle: Long, request: ByteArray): ByteArray
    external fun openStream(handle: Long, request: ByteArray): ByteArray
    external fun readStream(stream: Long, offset: Long, out: ByteArray, at: Int, length: Int): Int
    external fun closeStream(stream: Long)
    external fun clearChat(handle: Long, request: ByteArray): ByteArray
    external fun chatFiles(handle: Long, request: ByteArray): ByteArray
    external fun deleteChatFiles(handle: Long, request: ByteArray): ByteArray
    external fun storageOverview(handle: Long): ByteArray
    external fun retentionPreview(handle: Long, request: ByteArray): ByteArray
    external fun setRetention(handle: Long, request: ByteArray): ByteArray
    external fun setGroupAvatar(handle: Long, request: ByteArray): ByteArray
    external fun download(handle: Long, request: ByteArray): ByteArray
    external fun pauseDownload(handle: Long, request: ByteArray): ByteArray
    external fun resumeDownload(handle: Long, request: ByteArray): ByteArray
    external fun cancelDownload(handle: Long, request: ByteArray): ByteArray
    external fun markRead(handle: Long, request: ByteArray): ByteArray
    external fun callInbox(handle: Long): ByteArray
    external fun groupCalls(handle: Long): ByteArray
    external fun stopMedia(handle: Long): ByteArray
    external fun groupLevels(handle: Long): ByteArray
    external fun mediaSnapshot(handle: Long): ByteArray?
    external fun placeCall(handle: Long, request: ByteArray): ByteArray?
    external fun acceptCall(handle: Long, request: ByteArray): ByteArray?
    external fun declineCall(handle: Long, request: ByteArray): ByteArray?
    external fun hangUpCall(handle: Long, request: ByteArray): ByteArray?
    external fun muteCall(handle: Long, request: ByteArray): ByteArray?
    external fun groupCall(handle: Long, request: ByteArray): ByteArray?
    external fun remoteAccess(handle: Long, request: ByteArray): ByteArray
    external fun requestControl(handle: Long, request: ByteArray): ByteArray
    external fun controlState(handle: Long): ByteArray
    external fun sendControl(handle: Long, request: ByteArray): ByteArray?
    external fun sendClipboard(handle: Long, request: ByteArray): ByteArray
    external fun clipboardState(handle: Long): ByteArray
    external fun takeClipboard(handle: Long): ByteArray
    external fun confirmClipboard(handle: Long, request: ByteArray): ByteArray?
    /** Begin or stop taking in the cursor of the computer we control; [waitCursor] hands it on. */
    external fun watchCursor(handle: Long, on: Boolean)
    external fun waitCursor(timeout: Int): ByteArray?
    external fun startGroupCall(handle: Long, request: ByteArray): ByteArray?
    external fun joinGroupCall(handle: Long, request: ByteArray): ByteArray?
    external fun leaveGroupCall(handle: Long, request: ByteArray): ByteArray?
    external fun dismissGroupCall(handle: Long, request: ByteArray): ByteArray?
    external fun groupCallState(handle: Long, request: ByteArray): ByteArray?
    external fun startMedia(handle: Long, request: ByteArray): ByteArray?
    external fun mediaCommand(handle: Long, request: ByteArray): ByteArray?
    external fun waitCalls(revision: Long, timeout: Int): Long
    external fun waitMedia(handle: Long, seen: Long, timeout: Int): Long
    external fun mediaProbe(): ByteArray?
    external fun senderLease(handle: Long): Long
    external fun receiverLease(handle: Long, tag: ByteArray?): Long
    external fun releaseLease(lease: Long)
    external fun pushFrame(
        lease: Long, luma: java.nio.ByteBuffer, lumaStride: Int, blue: java.nio.ByteBuffer, red: java.nio.ByteBuffer,
        stride: Int, step: Int, width: Int, height: Int,
    ): Int
    external fun attachSurface(lease: Long, surface: android.view.Surface?): Int
    external fun renderFrame(lease: Long): Int
    external fun pictureSize(lease: Long): Long
}
