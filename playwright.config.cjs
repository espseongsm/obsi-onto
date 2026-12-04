const {defineConfig} = require('@playwright/test');

module.exports = defineConfig({
  testDir: './tests/browser',
  workers: 1,
  retries: 0,
  forbidOnly: !!process.env.CI,
  use: {baseURL: 'http://127.0.0.1:8771', headless: true},
  webServer: {
    command: 'node tests/browser_server.cjs',
    url: 'http://127.0.0.1:8771',
    reuseExistingServer: false,
    timeout: 30000,
  },
});
