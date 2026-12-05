# --- yak-tool: r_stats
# description: summarize a comma-separated list of finite numbers with R
# args: values (string) comma-separated finite numbers
# arg-mode: argv
# tier: read
# timeout: 10

args <- commandArgs(trailingOnly = TRUE)
if (length(args) != 1L || !nzchar(trimws(args[[1L]]))) {
  stop("expected one nonempty comma-separated list", call. = FALSE)
}
if (grepl(",$", trimws(args[[1L]]))) {
  stop("empty value after trailing comma", call. = FALSE)
}
values <- suppressWarnings(as.numeric(strsplit(args[[1L]], ",", fixed = TRUE)[[1L]]))
if (!length(values) || any(!is.finite(values))) {
  stop("every value must be a finite number", call. = FALSE)
}
cat(sprintf("count: %d\nmean: %.10g\nmedian: %.10g\nmin: %.10g\nmax: %.10g\n",
            length(values), mean(values), median(values), min(values), max(values)))
