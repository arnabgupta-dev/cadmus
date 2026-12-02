---
title: Relations
section: Guides
order: 130
summary: Links between models - foreign keys and many-to-many fields, how the admin and the API show them, and deleting linked records.
---

A link from one model to another (a foreign key) is a `references` field. Generate the model
being pointed to first:

```sh
cadmus generate model Author name:string email:string
cadmus generate model Post title:string author:references editor:references=author?
```

- `author:references` adds an `author_id` field pointing at `author`.
- `editor:references=author?` adds an optional `editor_id` that also points at `author`.
- A model can point to itself: `parent:references=category?` on `Category`.

Migrations create the database constraint that keeps the links valid.

## In the admin

- On forms, a link is a dropdown of the related records, by name.
- Lists show the related record's name, linked to it, instead of its number.
- A record is named by its first text field (`name`, `title`, ...). Choose another with
  `ModelOptions::new().display_field("email")`.
- Above 200 related records, a search box takes the dropdown's place: type part of a name
  (or an id) and pick from the records that match. It looks in the related model's
  `search_fields`, or its text fields, and offers only the records the account may see; the
  same box serves `list_filter`, inline tables and many-to-many fields, which collect one
  record at a time. With JavaScript turned off, the form takes the id and says which record
  it currently points to.
- Names are shown only to accounts that may view the related model; others see and edit the
  plain number.
- `list_filter(["author_id"])` filters by the related records, by name.
- A record's page lists the records that point to it: an author's page shows their first
  posts, with **See all** (the post list filtered to that author) and **Add** (a new post
  already pointing to the author).

## Editing them on the record's page (inlines)

To add, change and delete an author's books on the author's own page, make them an inline
of the author:

```rust
.model::<author::Entity>(
    ModelOptions::new().inline(Inline::new("book").fields(["title", "year", "in_print"])),
)
```

The author's form then has a table of their books, with a **Delete** box on each row and an
empty row to add one (`.extra(3)` offers three; `.extra(0)` none). Saving the form saves the
author and every row that changed. The table replaces the list of books under the form.

- `Inline::new("book")` names the other model; `.via("author_id")` the column pointing to
  the record, needed only if it has more than one pointing here (`author_id` and
  `editor_id`).
- `.fields([...])` chooses the columns, in order. By default every column of the book form is
  shown, except its primary key, the column pointing to the author, rich text and files,
  which inlines leave out. `.label("Published books")` changes the heading.
- Each row goes through the books' own rules: the account needs the permissions on books to
  add, change or delete rows there (with view only, the table is read-only), locked rows
  and read-only columns are shown but not editable, the books' save hooks run, and an
  account that only sees its own books sees only those. A row can only be one of this
  author's: the form cannot reach other rows.
- The author is saved first, then the rows one by one. A row the book model refuses, such
  as a year that is not a number, is shown again with its error and what was typed, while
  the others are saved; the page says which rows were not. If the author itself is refused,
  nothing is saved and every row is shown as typed.
- A table shows the first 50 rows, with **See all** for more; **Open** goes to a row's own
  page.

## In the API

The API reads and writes the id itself: `"author_id": 3`. Filter with `?author_id=3`.

## Many-to-many

A post can have many tags, and a tag many posts. Generate the model linked to first, then a
`many` field:

```sh
cadmus generate model Tag name:string
cadmus generate model Post title:string tags:many
```

`tags:many` links to the model `tag` (the field name without its last `s`); name another with
`readers:many=user`. The links are kept in a table of their own, `post_tags`, generated as
`src/models/post_tags.rs` and created by the next migration. Removing a post or a tag
removes its links.

- **In the admin**, the post form has a checkbox per tag. Add `"tags"` to `list_display` to
  show them in the list, and to `list_filter` for a dropdown of tags above it.
- **In the API**, the field is a list of ids: `"tags": [1, 3]`. Send a new list to replace
  the links (a `PATCH` that leaves `tags` out keeps them). Filter with `?tags=3`. Ids that do
  not exist are refused with `422`.

Without the generator, write the link table as an entity with a `belongs_to` relation to
each side, and register the field:

```rust
ModelOptions::new().many_to_many::<post_tags::Entity>(
    "tags",
    post_tags::Column::PostId,
    post_tags::Column::TagId,
)
```

## Deleting

A record that others still point to cannot be deleted: the admin says so, and the API
answers `409`. "Delete selected" keeps such rows and says how many.

## Hand-written relations

Any `belongs_to` relation in an entity is picked up the same way:

```rust
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::author::Entity",
        from = "Column::AuthorId",
        to = "super::author::Column::Id",
        on_delete = "Cascade"
    )]
    Author,
}
```

`on_delete = "Cascade"` deletes a post when its author is deleted, instead of refusing.
