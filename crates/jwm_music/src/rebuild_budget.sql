-- Two bounded index ranges skip the victim root entirely. Avoid counting
-- the whole library or loading surviving metadata for a broad remainder.
SELECT CASE
  WHEN EXISTS(SELECT 1 FROM tracks INDEXED BY tracks_by_root WHERE root_id<?1
              UNION ALL SELECT 1 FROM tracks INDEXED BY tracks_by_root WHERE root_id>?1
              LIMIT 1 OFFSET 512) THEN 0
  WHEN NOT EXISTS(SELECT 1 FROM tracks INDEXED BY tracks_by_root WHERE root_id=?1
                  LIMIT 1 OFFSET 8191) THEN 0
  ELSE (SELECT coalesce(sum(length(CAST(title AS BLOB))+length(CAST(artist AS BLOB))+
                            length(CAST(album AS BLOB))+length(CAST(path AS BLOB))),0)
        FROM (SELECT title,artist,album,path FROM tracks INDEXED BY tracks_by_root WHERE root_id<?1
              UNION ALL
              SELECT title,artist,album,path FROM tracks INDEXED BY tracks_by_root WHERE root_id>?1)
       ) <= 2097152
END
