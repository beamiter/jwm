INSERT INTO docs (root_id,relative,parent,item,version,kind,title,detail,folded,enriched)
SELECT (SELECT id FROM research_stage_root), relative,parent,item,version,kind,title,detail,folded,enriched
FROM research_stage WHERE folded IS NOT NULL
ON CONFLICT(root_id,relative) DO UPDATE SET
    parent=excluded.parent,item=excluded.item,version=excluded.version,kind=excluded.kind,
    title=excluded.title,detail=excluded.detail,folded=excluded.folded,enriched=excluded.enriched
WHERE docs.version!=excluded.version OR docs.parent!=excluded.parent OR docs.item!=excluded.item
   OR docs.kind!=excluded.kind OR docs.enriched!=excluded.enriched OR docs.folded!=excluded.folded;

DELETE FROM question_cjk WHERE rowid IN (
    SELECT d.id FROM docs d JOIN research_stage s ON d.relative=s.relative
    WHERE d.root_id=(SELECT id FROM research_stage_root) AND s.folded IS NOT NULL
);

INSERT INTO question_cjk(rowid,tokens)
SELECT d.id,jwm_cjk_tokens(s.folded) FROM research_stage s
JOIN docs d ON d.relative=s.relative AND d.root_id=(SELECT id FROM research_stage_root)
WHERE s.folded IS NOT NULL;

UPDATE docs AS d SET parent=s.parent,item=s.item
FROM research_stage AS s
WHERE d.root_id = (SELECT id FROM research_stage_root) AND d.relative=s.relative
  AND d.version=s.version AND s.folded IS NULL AND (d.parent!=s.parent OR d.item!=s.item);

DELETE FROM research_pdf WHERE document_id IN (
    SELECT d.id FROM docs d JOIN research_stage s ON d.relative=s.relative
    WHERE d.root_id=(SELECT id FROM research_stage_root) AND s.folded IS NOT NULL
);

INSERT INTO research_pdf (document_id,page_count,examined_pages,text_pages,truncated,text_bytes)
SELECT d.id,s.page_count,s.examined_pages,s.text_pages,s.pdf_truncated,s.pdf_bytes
FROM docs d JOIN research_stage s ON d.relative=s.relative
WHERE d.root_id=(SELECT id FROM research_stage_root) AND s.kind=5 AND s.folded IS NOT NULL;

INSERT INTO research_pdf_pages (document_id,page,plain)
SELECT d.id,p.page,p.plain FROM docs d JOIN research_stage_pages p ON d.relative=p.relative
WHERE d.root_id=(SELECT id FROM research_stage_root);

DELETE FROM research_reference_sets WHERE document_id IN (
    SELECT d.id FROM docs d JOIN research_stage s ON d.relative=s.relative
    WHERE d.root_id=(SELECT id FROM research_stage_root) AND s.folded IS NOT NULL
);

INSERT INTO research_reference_sets (document_id,extractor_version,file_version,payload_bytes)
SELECT d.id,r.reference_extractor,d.version,s.reference_bytes
FROM research_stage_root r JOIN docs d ON d.root_id=r.id
JOIN research_stage s ON d.relative=s.relative WHERE s.reference_bytes IS NOT NULL;

INSERT INTO research_references (document_id,kind,target,byte_start,byte_end)
SELECT d.id,s.kind,s.target,s.byte_start,s.byte_end FROM docs d
JOIN research_stage_references s ON d.relative=s.relative
WHERE d.root_id=(SELECT id FROM research_stage_root);

INSERT INTO research_tags(document_id,tag)
SELECT d.id,t.tag FROM docs d JOIN research_stage_tags t ON d.relative=t.relative
WHERE d.root_id=(SELECT id FROM research_stage_root);

INSERT INTO research_reference_roots (root_id,generation,extractor_version)
SELECT r.id,r.generation,s.reference_extractor
FROM roots r JOIN research_stage_root s ON r.id=s.id WHERE true
ON CONFLICT(root_id) DO UPDATE SET
    generation=excluded.generation,extractor_version=excluded.extractor_version;

DELETE FROM research_key_sets WHERE document_id IN (
    SELECT d.id FROM docs d JOIN research_stage s ON d.relative=s.relative
    WHERE d.root_id=(SELECT id FROM research_stage_root) AND s.folded IS NOT NULL
);

INSERT INTO research_key_sets(document_id,file_version,payload_bytes)
SELECT d.id,d.version,SUM(2*length(n.relative)+2*length(CAST(n.key AS BLOB))+64)
FROM research_stage_names n JOIN docs d ON d.relative=n.relative
WHERE d.root_id=(SELECT id FROM research_stage_root)
GROUP BY d.id;

INSERT INTO research_name_keys(root_id,field,key,relative,document_id)
SELECT d.root_id,n.field,n.key,n.relative,d.id
FROM research_stage_names n JOIN docs d ON d.relative=n.relative
WHERE d.root_id=(SELECT id FROM research_stage_root);

INSERT INTO research_relevance_roots(root_id,generation,extractor_version)
SELECT r.id,r.generation,s.relevance_extractor
FROM roots r JOIN research_stage_root s ON r.id=s.id WHERE true
ON CONFLICT(root_id) DO UPDATE SET
    generation=excluded.generation,extractor_version=excluded.extractor_version;
