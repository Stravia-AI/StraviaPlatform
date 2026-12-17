ALTER TABLE projects ADD COLUMN icon TEXT NOT NULL DEFAULT 'orbit'
    CHECK (icon IN ('orbit', 'folder', 'box', 'code', 'rocket', 'globe', 'layers', 'flask-conical')
        OR (substr(icon, 1, 22) = 'data:image/png;base64,' AND length(icon) BETWEEN 23 AND 32768));
