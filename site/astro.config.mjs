// @ts-check
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import tailwindcss from '@tailwindcss/vite';

// https://astro.build/config
export default defineConfig({
  site: 'https://mcp-tool-shop-org.github.io',
  base: '/roll',
  integrations: [
    starlight({
      title: 'roll',
      description: 'RPG dice engine — expression parser, probability analyzer, loot tables, beautiful terminal output',
      disable404Route: true,
      social: [
        { icon: 'github', label: 'GitHub', href: 'https://github.com/mcp-tool-shop-org/roll' },
      ],
      expressiveCode: {
        styleOverrides: {
          borderRadius: '8px',
          borderColor: 'var(--ec-brdCol)',
          codeBackground: 'var(--ec-codeBg)',
        },
      },
      sidebar: [
        {
          label: 'Interactive Dice Lab',
          link: '/#dice-lab',
        },
        {
          label: 'Handbook',
          items: [{ autogenerate: { directory: 'handbook' } }],
        },
      ],
      customCss: ['./src/styles/starlight-custom.css'],
    }),
  ],
  vite: {
    plugins: [tailwindcss()],
  },
});
