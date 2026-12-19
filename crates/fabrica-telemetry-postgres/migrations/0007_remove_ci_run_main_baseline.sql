-- Only polling waits are known to be spurious. Preserve unrecognized contexts for investigation.
DELETE FROM execution_baselines
WHERE source = 'ci_run' AND branch_context = 'main_baseline';
