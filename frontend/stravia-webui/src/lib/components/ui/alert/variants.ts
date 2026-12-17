import { type VariantProps, tv } from 'tailwind-variants'

export const alertVariants = tv({
  base: "group/alert relative grid w-full min-w-0 grid-cols-1 gap-0.5 rounded-lg border px-2.5 py-2 text-left text-sm wrap-anywhere has-data-[slot=alert-action]:pr-14 has-[>svg]:grid-cols-[auto_minmax(0,1fr)] has-[>svg]:gap-x-2 *:min-w-0 *:[svg]:row-span-2 *:[svg]:translate-y-0.5 *:[svg]:text-current *:[svg:not([class*='size-'])]:size-4",
  variants: {
    variant: {
      default: 'bg-card text-card-foreground',
      destructive: 'bg-card border-destructive/40 text-destructive *:data-[slot=alert-description]:text-destructive',
      warning: 'bg-card border-warning/40 text-warning *:data-[slot=alert-description]:text-foreground',
      success: 'bg-card border-success/40 text-success *:data-[slot=alert-description]:text-foreground',
    },
  },
  defaultVariants: { variant: 'default' },
})

export type AlertVariant = VariantProps<typeof alertVariants>['variant']
