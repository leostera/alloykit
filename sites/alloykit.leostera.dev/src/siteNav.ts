import { siGithub } from "simple-icons";

export type SiteRoute = "home" | "benchmarks" | "correctness" | "research" | "play" | "changelog";

export interface SiteNavItem {
  readonly label: string;
  readonly href: string;
  readonly route?: Exclude<SiteRoute, "changelog">;
  readonly hash?: string;
  readonly activeRoute?: SiteRoute;
  readonly external?: boolean;
}

export const SITE_REPO_URL = "https://github.com/leostera/alloykit";

export const PRIMARY_NAV_ITEMS: readonly SiteNavItem[] = [
  { label: "How it works", href: "/#how-it-works", route: "home", hash: "#how-it-works" },
  { label: "Benchmarks", href: "/benchmarks", route: "benchmarks", activeRoute: "benchmarks" },
  { label: "Correctness", href: "/correctness", route: "correctness", activeRoute: "correctness" },
  { label: "Playground", href: "/play", route: "play", activeRoute: "play" },
  { label: "Changelog", href: "/changelog", activeRoute: "changelog" },
  { label: "Research", href: "/research", route: "research", activeRoute: "research" },
];

export const FOOTER_NAV_ITEMS: readonly SiteNavItem[] = [
  { label: "Benchmarks", href: "/benchmarks", route: "benchmarks" },
  { label: "Correctness", href: "/correctness", route: "correctness" },
  { label: "Playground", href: "/play", route: "play" },
  { label: "Changelog", href: "/changelog" },
  { label: "Research", href: "/research", route: "research" },
  { label: "setup.md", href: "/setup.md" },
  { label: "llms.txt", href: "/llms.txt" },
  { label: "GitHub", href: SITE_REPO_URL, external: true },
];

export const GITHUB_SVG_PATH = siGithub.path;
