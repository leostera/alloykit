import { alloykit } from "@alloykit/vite";
import react from "@vitejs/plugin-react";
import { cloudflare } from "@cloudflare/vite-plugin";
import { defineConfig } from "vite";

export default defineConfig({
  plugins: [react(), cloudflare(), alloykit()],
  worker: {
    format: "es",
  },
  server: {
    host: true,
    allowedHosts: true,
    port: 5180,
    fs: { allow: ["../.."] },
  },
});
