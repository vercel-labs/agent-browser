export type NavItem = {
  name: string;
  href: string;
};

export type NavSection = {
  title: string | null;
  items: NavItem[];
};

/** Public URL for the introduction page, whose source stays at `index.mdx`. */
export const docsIntroHref = "/introduction";

export const navigation: NavSection[] = [
  {
    title: null,
    items: [
      { name: "Introduction", href: docsIntroHref },
      { name: "Installation", href: "/installation" },
      { name: "Quick Start", href: "/quick-start" },
      { name: "Skills", href: "/skills" },
      { name: "Modern Web Guidance", href: "/modern-web-guidance" },
    ],
  },
  {
    title: "Reference",
    items: [
      { name: "Commands", href: "/commands" },
      { name: "Configuration", href: "/configuration" },
      { name: "Plugins", href: "/plugins" },
      { name: "Selectors", href: "/selectors" },
      { name: "Snapshots", href: "/snapshots" },
    ],
  },
  {
    title: "Features",
    items: [
      { name: "Sessions", href: "/sessions" },
      { name: "Dashboard", href: "/dashboard" },
      { name: "Diffing", href: "/diffing" },
      { name: "Network", href: "/network" },
      { name: "CDP Mode", href: "/cdp-mode" },
      { name: "WebMCP", href: "/webmcp" },
      { name: "Personal Agent Protocol", href: "/poppy" },
      { name: "Streaming", href: "/streaming" },
      { name: "Video Recording", href: "/recording" },
      { name: "WebGPU", href: "/webgpu" },
      { name: "Debugging", href: "/debugging" },
      { name: "Profiler", href: "/profiler" },
      { name: "React & Web Vitals", href: "/react" },
      { name: "Files & Clipboard", href: "/files" },
      { name: "Init Scripts", href: "/init-scripts" },
      { name: "Proxy", href: "/proxy" },
      { name: "iOS Simulator", href: "/ios" },
      { name: "Ladybird", href: "/ladybird" },
      { name: "Security", href: "/security" },
      { name: "Next.js + Vercel", href: "/next" },
      { name: "eve Extension", href: "/eve" },
      { name: "Native Mode", href: "/native-mode" },
    ],
  },
  {
    title: "Providers",
    items: [
      { name: "AgentCore", href: "/providers/agentcore" },
      { name: "Browser Use", href: "/providers/browser-use" },
      { name: "Browserbase", href: "/providers/browserbase" },
      { name: "Browserless", href: "/providers/browserless" },
      { name: "Kernel", href: "/providers/kernel" },
      { name: "Panerelay", href: "/providers/panerelay" },
      {
        name: "Remote Agent Browser",
        href: "/providers/remote-agent-browser",
      },
    ],
  },
  {
    title: "Engines",
    items: [
      { name: "Chrome", href: "/engines/chrome" },
      { name: "Lightpanda", href: "/engines/lightpanda" },
      { name: "Firefox", href: "/engines/firefox" },
      { name: "Obscura", href: "/engines/obscura" },
    ],
  },
  {
    title: null,
    items: [{ name: "Changelog", href: "/changelog" }],
  },
];

export const allDocsPages: NavItem[] = navigation.flatMap(
  (section) => section.items,
);
