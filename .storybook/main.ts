import type { StorybookConfig } from '@storybook/react-vite'
import react from '@vitejs/plugin-react'

export default {
  framework: '@storybook/react-vite',
  stories: ['../apps/web/src/**/*.stories.tsx', '../packages/ui/src/**/*.stories.tsx'],
  viteFinal(config) {
    config.plugins = [...(config.plugins ?? []), react()]
    return config
  },
} satisfies StorybookConfig
