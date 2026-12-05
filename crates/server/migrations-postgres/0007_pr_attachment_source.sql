-- LLM-856: an attachment `--pr` made has the source 'pr', so the next
-- `--pr` replaces it. Before, `--pr` attached with the source 'manual';
-- give those the source 'pr' too.
UPDATE attachments SET source = 'pr'
WHERE source = 'manual'
  AND url = (SELECT git_pr FROM issues WHERE issues.id = attachments.issue_id);
