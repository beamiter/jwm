INSERT INTO research_stage
    (relative,parent,item,version,kind,title,detail,folded,enriched,
     page_count,examined_pages,text_pages,pdf_truncated,pdf_bytes,reference_bytes)
SELECT w.relative,w.parent,r.item,r.version,r.kind,r.title,r.detail,r.folded,r.enriched,
       r.page_count,r.examined_pages,r.text_pages,r.pdf_truncated,r.pdf_bytes,r.reference_bytes
FROM research_batch b JOIN research_work w ON w.relative=b.relative AND w.ticket=b.ticket
JOIN research_ready r ON r.root_id=w.root_id AND r.relative=w.relative
WHERE w.root_id=(SELECT id FROM research_stage_root) AND r.folded IS NOT NULL;

INSERT INTO research_stage_pages(relative,page,plain)
SELECT p.relative,p.page,p.plain FROM research_ready_pages p JOIN research_stage s USING(relative)
WHERE p.root_id=(SELECT id FROM research_stage_root);

INSERT INTO research_stage_references(relative,kind,target,byte_start,byte_end)
SELECT r.relative,r.kind,r.target,r.byte_start,r.byte_end
FROM research_ready_references r JOIN research_stage s USING(relative)
WHERE r.root_id=(SELECT id FROM research_stage_root);

INSERT INTO research_stage_tags(relative,tag)
SELECT t.relative,t.tag FROM research_ready_tags t JOIN research_stage s USING(relative)
WHERE t.root_id=(SELECT id FROM research_stage_root);

INSERT INTO research_stage_names(relative,field,key)
SELECT n.relative,n.field,n.key FROM research_ready_names n JOIN research_stage s USING(relative)
WHERE n.root_id=(SELECT id FROM research_stage_root);

DELETE FROM docs WHERE root_id=(SELECT id FROM research_stage_root) AND relative IN (
    SELECT relative FROM research_batch WHERE relative NOT IN (SELECT relative FROM research_stage)
);
