import { type VariantProps, tv } from 'tailwind-variants'

export const badgeVariants = tv({
  base: 'group/badge inline-flex w-fit min-w-0 max-w-full items-center justify-center gap-1 border border-transparent font-medium wrap-anywhere whitespace-normal transition-colors duration-[140ms] focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50 aria-invalid:border-destructive aria-invalid:ring-destructive/20 [&>svg]:pointer-events-none [&>svg]:size-3 [&>svg]:shrink-0',
  variants: {
    size: {
      default: 'min-h-5 rounded-4xl px-2 text-xs has-data-[icon=inline-end]:pr-1.5 has-data-[icon=inline-start]:pl-1.5',
      compact: 'min-h-5 rounded-4xl px-1.5 text-[0.6875rem] leading-4',
      xs: 'min-h-4 rounded-sm px-1.5 text-[0.625rem] leading-3.5',
    },
    variant: {
      default: 'bg-primary text-primary-foreground [a]:hover:bg-primary/80',
      secondary: 'bg-secondary text-secondary-foreground [a]:hover:bg-secondary/80',
      warning: 'border-warning/40 bg-warning/10 text-warning [a]:hover:bg-warning/15',
      success: 'border-success/40 bg-success/10 text-success [a]:hover:bg-success/15',
      destructive:
        'bg-destructive/10 text-destructive focus-visible:ring-destructive/20 dark:bg-destructive/20 dark:focus-visible:ring-destructive/40 [a]:hover:bg-destructive/20',
      outline: 'border-border text-foreground [a]:hover:bg-muted [a]:hover:text-muted-foreground',
      ghost: 'hover:bg-muted hover:text-muted-foreground dark:hover:bg-muted/50',
      link: 'text-primary underline-offset-4 hover:underline',
    },
  },
  defaultVariants: { variant: 'default', size: 'default' },
})

export type BadgeVariant = VariantProps<typeof badgeVariants>['variant']
export type BadgeSize = VariantProps<typeof badgeVariants>['size']
