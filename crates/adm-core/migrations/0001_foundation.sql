CREATE TABLE projects (
    id TEXT NOT NULL PRIMARY KEY
);

CREATE TABLE tasks (
    id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id),
    title TEXT NOT NULL CHECK (length(trim(title)) > 0),
    state TEXT NOT NULL CHECK (state IN ('open', 'completed'))
);
