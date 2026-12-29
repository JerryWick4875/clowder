// Open a fresh workbench without carrying any account or interaction state.
self.addEventListener('notificationclick', (event) => {
  event.notification.close()
  event.waitUntil(self.clients.openWindow('/inbox'))
})
