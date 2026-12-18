import { defineConfig } from "vitepress";

export default defineConfig({
    title: "Saluki",
    description: "A toolkit for building telemetry data planes in Rust.",
    base: "/saluki/",
    cleanUrls: true,
    lastUpdated: true,
    themeConfig: {
        search: {
            provider: "local",
        },

        footer: {
            copyright: "Copyright © 2024-Present Datadog, Inc.",
        },

        editLink: {
            pattern: "https://github.com/DataDog/saluki/edit/main/docs/:path",
            text: "Edit this page on GitHub",
        },

        lastUpdated: {
            text: "Updated at",
            formatOptions: {
                dateStyle: "full",
                timeStyle: "medium",
            },
        },

        nav: [
            { text: "Home", link: "/" },
            { text: "Developer Guide", link: "/development" },
        ],

        sidebar: [
            {
                text: "Developer Guide",
                items: [
                    { text: "Agent Guide", link: "/development/agents" },
                    { text: "Common Language", link: "/development/common-language" },
                    { text: "Style Guide", link: "/development/style-guide" },
                    { text: "Conventions", link: "/development/conventions" },
                    { text: "Contributing", link: "/development/contributing" },
                    { text: "How We Review", link: "/development/how-we-review" },
                    { text: "Code Review", link: "/development/code-review" },
                    { text: "Testing", link: "/development/testing" },
                    { text: "Panoramic Cases", link: "/development/panoramic" },
                    { text: "Agent Differences", link: "/development/agent-differences" },
                    { text: "Testing Patterns", link: "/development/testing-patterns" },
                    { text: "Configuration System", link: "/development/configuration-system" },
                    { text: "Datadog Agent Version", link: "/development/agent-version" },
                    { text: "CI Images", link: "/development/ci-images" },
                    { text: "Devcontainer Updates", link: "/development/devcontainer-updates" },
                ],
            },
            {
                text: "Reference Docs",
                items: [
                    { text: "Architecture", link: "/reference/architecture" },
                    { text: "ADRs", link: "/reference/adrs" },
                    { text: "Proposals", link: "/reference/proposals" },
                ],
            },
            {
                text: "Agent Data Plane",
                items: [
                    { text: "Overview", link: "/agent-data-plane" },
                    { text: "Internal Telemetry", link: "/agent-data-plane/telemetry" },
                    { text: "Supervision Tree", link: "/agent-data-plane/supervision-tree" },
                    { text: "Memory Management", link: "/agent-data-plane/memory" },
                    { text: "Inspect DogStatsD Contexts", link: "/agent-data-plane/dogstatsd-top" },
                    { text: "Releasing", link: "/agent-data-plane/releasing" },
                    {
                        text: "Configuration",
                        items: [
                            { text: "Configuration", link: "/agent-data-plane/configuration/configuration" },
                            { text: "Declarative Routing", link: "/agent-data-plane/configuration/declarative-routing" },
                        ],
                    },
                ],
            },
        ],

        outline: {
            level: [2, 3],
        },

        socialLinks: [{ icon: "github", link: "https://github.com/DataDog/saluki" }],
    },

    srcExclude: ["reference/adrs/_template.md", "reference/proposals/_template.md", "development/plans/**", "**/codereview_guideline.md"],

    vite: {
        server: {
            allowedHosts: true,
        },
    },
});
